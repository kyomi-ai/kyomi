// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP connections a workspace admin defines, and their stored credentials.
//!
//! A connection belongs to a workspace, like a datasource. Managing it needs
//! [`Permission::ManageDatasources`]; every member may list and read it and, in
//! private mode, store their own token. No return value carries a secret, except
//! [`resolve_credential`], whose [`McpSecret`] is for the outbound client only.
//!
//! Every write that depends on a connection's address or credential mode starts
//! by locking its row, so a token being saved while an admin switches the mode or
//! changes the address either lands before the change (which then deletes it) or
//! is refused after it.
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::{
    DbPool, Error, Result, db_execute, db_fetch_all, db_fetch_optional, db_with_pool,
};
use kyomi_mcp_client::DeploymentPolicy;
use kyomi_types::Permission;
use kyomi_types::mcp_connection::{
    McpAuthKind, McpConnection, McpConnectionUpdate, McpCredentialMode, NewMcpConnection,
};

use crate::datasource_service::slugify;
use crate::middleware::AuthUser;
use crate::permissions::permissions_for;
use crate::user_service::{get_user_by_id, get_workspace_user};

const COLUMNS: &str =
    "connection_id, workspace_id, name, slug, endpoint, auth_kind, credential_mode";

const UPSERT_SHARED: &str = "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret, needs_sign_in) VALUES ($1, $2, $3, FALSE) ON CONFLICT (connection_id) WHERE user_id IS NULL DO UPDATE SET encrypted_secret = excluded.encrypted_secret, needs_sign_in = FALSE";
const UPSERT_USER: &str = "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret, needs_sign_in) VALUES ($1, $2, $3, FALSE) ON CONFLICT (connection_id, user_id) WHERE user_id IS NOT NULL DO UPDATE SET encrypted_secret = excluded.encrypted_secret, needs_sign_in = FALSE";

/// Secret material for trusted network adapters only; never serialize or log it.
pub struct McpSecret(pub(crate) String);
impl std::fmt::Debug for McpSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpSecret([REDACTED])")
    }
}
impl McpSecret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// A stored credential and whether its owner has to sign in again.
#[derive(Debug)]
pub struct McpCredential {
    pub secret: McpSecret,
    pub needs_sign_in: bool,
}

/// Where to connect and what to authenticate with, read in one statement so the
/// credential always belongs to the address returned with it.
#[derive(Debug)]
pub struct ResolvedMcpCredential {
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
    /// The shared credential, or the acting user's own in private mode.
    pub credential: Option<McpCredential>,
}

/// The outbound transport rule for this deployment: Kyomi Cloud reaches public
/// HTTPS addresses only; self-hosted and desktop reach any address, over HTTP too.
pub fn transport_policy(deployment: Deployment) -> DeploymentPolicy {
    match deployment {
        Deployment::KyomiCloud => DeploymentPolicy::default(),
        Deployment::SelfHosted => DeploymentPolicy::any_address(),
    }
}

fn not_found() -> Error {
    Error::NotFound("MCP connection".into())
}

#[derive(sqlx::FromRow)]
struct Row {
    connection_id: String,
    workspace_id: String,
    name: String,
    slug: String,
    endpoint: String,
    auth_kind: String,
    credential_mode: String,
}

fn parse_auth_kind(value: &str) -> Result<McpAuthKind> {
    McpAuthKind::parse(value)
        .ok_or_else(|| Error::Internal("invalid stored MCP authentication kind".into()))
}

fn parse_credential_mode(value: &str) -> Result<McpCredentialMode> {
    McpCredentialMode::parse(value)
        .ok_or_else(|| Error::Internal("invalid stored MCP credential mode".into()))
}

fn dto(row: Row) -> Result<McpConnection> {
    Ok(McpConnection {
        auth_kind: parse_auth_kind(&row.auth_kind)?,
        credential_mode: parse_credential_mode(&row.credential_mode)?,
        connection_id: row.connection_id,
        workspace_id: row.workspace_id,
        name: row.name,
        slug: row.slug,
        endpoint: row.endpoint,
    })
}

fn workspace(auth: &AuthUser) -> Result<&str> {
    auth.workspace
        .workspace_id
        .as_deref()
        .ok_or_else(|| Error::Forbidden("an active workspace is required".into()))
}

fn require_manage(auth: &AuthUser) -> Result<&str> {
    if !permissions_for(auth).contains(&Permission::ManageDatasources) {
        return Err(Error::Forbidden("Workspace admin access required".into()));
    }
    workspace(auth)
}

/// Canonicalize an address. No DNS lookup happens here: the transport checks the
/// addresses it connects to ([`transport_policy`]). The messages never repeat the
/// input, which may carry a secret.
fn canonical_endpoint(
    value: &str,
    deployment: Deployment,
    auth_kind: McpAuthKind,
) -> Result<String> {
    let url = url::Url::parse(value)
        .map_err(|_| Error::BadRequest("the MCP address is not a valid URL".into()))?;
    let https_required = deployment == Deployment::KyomiCloud || auth_kind == McpAuthKind::Oauth;
    let scheme_allowed = url.scheme() == "https" || (!https_required && url.scheme() == "http");
    if !scheme_allowed {
        return Err(Error::BadRequest(if https_required {
            "the MCP address must use HTTPS".into()
        } else {
            "the MCP address must use HTTP or HTTPS".into()
        }));
    }
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::BadRequest(
            "the MCP address must not contain credentials, a query or a fragment".into(),
        ));
    }
    Ok(url.to_string())
}

fn valid_name(name: &str) -> Result<&str> {
    if name.is_empty() || name != name.trim() {
        return Err(Error::BadRequest(
            "the MCP connection needs a name without surrounding spaces".into(),
        ));
    }
    Ok(name)
}

fn valid_slug(slug: &str) -> Result<String> {
    if slug.is_empty() || slugify(slug) != slug {
        return Err(Error::BadRequest(
            "a slug uses lowercase letters, digits and single hyphens".into(),
        ));
    }
    Ok(slug.to_string())
}

fn valid_token(token: &str) -> Result<()> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::BadRequest(
            "a token is printable characters without spaces".into(),
        ));
    }
    Ok(())
}

/// Turns the unique constraints on name and slug into a conflict.
fn duplicate(error: sqlx::Error) -> Error {
    if error
        .as_database_error()
        .is_some_and(|e| e.is_unique_violation())
    {
        Error::Conflict("an MCP connection with this name or slug already exists".into())
    } else {
        error.into()
    }
}

/// All connections of the caller's workspace, by name.
pub async fn list_connections(pool: &DbPool, auth: &AuthUser) -> Result<Vec<McpConnection>> {
    let workspace_id = workspace(auth)?;
    let rows = db_fetch_all!(
        pool,
        Row,
        sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM mcp_connections WHERE workspace_id = $1 ORDER BY name"
        )),
        workspace_id
    )?;
    rows.into_iter().map(dto).collect()
}

pub async fn get_connection(pool: &DbPool, auth: &AuthUser, id: &str) -> Result<McpConnection> {
    find(pool, workspace(auth)?, id).await
}

async fn find(pool: &DbPool, workspace_id: &str, id: &str) -> Result<McpConnection> {
    let row = db_fetch_optional!(
        pool,
        Row,
        sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM mcp_connections WHERE connection_id = $1 AND workspace_id = $2"
        )),
        id,
        workspace_id
    )?
    .ok_or_else(not_found)?;
    dto(row)
}

pub async fn create_connection(
    pool: &DbPool,
    auth: &AuthUser,
    deployment: Deployment,
    input: NewMcpConnection,
) -> Result<McpConnection> {
    let workspace_id = require_manage(auth)?;
    let name = valid_name(&input.name)?;
    let slug = match &input.slug {
        Some(slug) => valid_slug(slug)?,
        None => valid_slug(&slugify(name))
            .map_err(|_| Error::BadRequest("this name needs a slug of its own".into()))?,
    };
    let endpoint = canonical_endpoint(&input.endpoint, deployment, input.auth_kind)?;
    let id = format!("mcp-{}", uuid::Uuid::new_v4().simple());
    db_execute!(
        pool,
        "INSERT INTO mcp_connections (connection_id, workspace_id, name, slug, endpoint, auth_kind, credential_mode) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &id,
        workspace_id,
        name,
        &slug,
        &endpoint,
        input.auth_kind.as_str(),
        input.credential_mode.as_str()
    )
    .map_err(duplicate)?;
    find(pool, workspace_id, &id).await
}

/// Edit a connection. A new address or authentication kind deletes the stored
/// credentials and pending sign-ins, which belong to the old ones.
pub async fn update_connection(
    pool: &DbPool,
    auth: &AuthUser,
    deployment: Deployment,
    id: &str,
    input: McpConnectionUpdate,
) -> Result<McpConnection> {
    let workspace_id = require_manage(auth)?;
    let name = valid_name(&input.name)?;
    let slug = input.slug.as_deref().map(valid_slug).transpose()?;
    let endpoint = canonical_endpoint(&input.endpoint, deployment, input.auth_kind)?;
    db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query(
            "UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if locked != 1 {
            return Err(not_found());
        }
        let (old_endpoint, old_auth_kind): (String, String) = sqlx::query_as(
            "SELECT endpoint, auth_kind FROM mcp_connections WHERE connection_id = $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE mcp_connections SET name = $2, slug = COALESCE($3, slug), endpoint = $4, auth_kind = $5 WHERE connection_id = $1")
            .bind(id).bind(name).bind(slug.as_deref()).bind(&endpoint).bind(input.auth_kind.as_str())
            .execute(&mut *tx).await.map_err(duplicate)?;
        if old_endpoint != endpoint || old_auth_kind != input.auth_kind.as_str() {
            sqlx::query("DELETE FROM mcp_connection_credentials WHERE connection_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM mcp_auth_transactions WHERE connection_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    });
    find(pool, workspace_id, id).await
}

/// Switch between shared and private credentials. A change deletes the stored
/// credentials and pending sign-ins.
pub async fn set_credential_mode(
    pool: &DbPool,
    auth: &AuthUser,
    id: &str,
    mode: McpCredentialMode,
) -> Result<McpConnection> {
    let workspace_id = require_manage(auth)?;
    db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query(
            "UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if locked != 1 {
            return Err(not_found());
        }
        let changed = sqlx::query("UPDATE mcp_connections SET credential_mode = $2 WHERE connection_id = $1 AND credential_mode <> $2")
            .bind(id).bind(mode.as_str()).execute(&mut *tx).await?.rows_affected();
        if changed == 1 {
            sqlx::query("DELETE FROM mcp_connection_credentials WHERE connection_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM mcp_auth_transactions WHERE connection_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    });
    find(pool, workspace_id, id).await
}

pub async fn delete_connection(pool: &DbPool, auth: &AuthUser, id: &str) -> Result<()> {
    let workspace_id = require_manage(auth)?;
    let deleted = db_execute!(
        pool,
        "DELETE FROM mcp_connections WHERE connection_id = $1 AND workspace_id = $2",
        id,
        workspace_id
    )?
    .rows_affected();
    if deleted != 1 {
        return Err(not_found());
    }
    Ok(())
}

/// Store the token everyone in the workspace uses. `endpoint` is the address the
/// token was entered for, as returned by [`get_connection`].
pub async fn set_shared_token(
    pool: &DbPool,
    auth: &AuthUser,
    id: &str,
    endpoint: &str,
    token: &str,
    key: &[u8; 32],
) -> Result<()> {
    let workspace_id = require_manage(auth)?;
    store_token(pool, workspace_id, id, endpoint, None, token, key).await
}

/// Store the caller's own token on a private-credential connection. `endpoint` is
/// the address the token was entered for, as returned by [`get_connection`].
pub async fn set_own_token(
    pool: &DbPool,
    auth: &AuthUser,
    id: &str,
    endpoint: &str,
    token: &str,
    key: &[u8; 32],
) -> Result<()> {
    let workspace_id = workspace(auth)?;
    store_token(
        pool,
        workspace_id,
        id,
        endpoint,
        Some(&auth.user_id),
        token,
        key,
    )
    .await
}

/// Write the shared credential (`owner` is `None`) or `owner`'s own, if the
/// connection still has `endpoint` and the matching credential mode.
async fn store_token(
    pool: &DbPool,
    workspace_id: &str,
    id: &str,
    endpoint: &str,
    owner: Option<&str>,
    token: &str,
    key: &[u8; 32],
) -> Result<()> {
    valid_token(token)?;
    let encrypted = crate::encryption::encrypt(token, key)?;
    let (mode, upsert) = match owner {
        Some(_) => (McpCredentialMode::Private, UPSERT_USER),
        None => (McpCredentialMode::Shared, UPSERT_SHARED),
    };
    let stored = db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query("UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND workspace_id = $2 AND endpoint = $3 AND credential_mode = $4 AND auth_kind = 'bearer'")
            .bind(id).bind(workspace_id).bind(endpoint).bind(mode.as_str())
            .execute(&mut *tx).await?.rows_affected();
        if locked == 1 {
            sqlx::query(upsert)
                .bind(id)
                .bind(owner)
                .bind(&encrypted)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok::<bool, Error>(locked == 1)
    })?;
    if stored {
        return Ok(());
    }
    // The connection did not accept the token; say why.
    let connection = find(pool, workspace_id, id).await?;
    Err(if connection.auth_kind != McpAuthKind::Bearer {
        Error::BadRequest("this MCP connection does not use a token".into())
    } else if connection.credential_mode != mode {
        Error::Conflict(format!(
            "this MCP connection uses {} credentials",
            connection.credential_mode.as_str()
        ))
    } else {
        Error::Conflict("the MCP connection changed; reload and enter the token again".into())
    })
}

/// Remove the caller's own token. Removing one that was never set is not an error.
pub async fn clear_own_token(pool: &DbPool, auth: &AuthUser, id: &str) -> Result<()> {
    let workspace_id = workspace(auth)?;
    find(pool, workspace_id, id).await?;
    db_execute!(
        pool,
        "DELETE FROM mcp_connection_credentials WHERE connection_id = $1 AND user_id = $2",
        id,
        &auth.user_id
    )?;
    Ok(())
}

/// The address and credential for `user_id` acting in `workspace_id`: the shared
/// credential, or the user's own in private mode, or none. A deactivated user, or
/// one who is not an active member of the workspace, resolves nothing.
pub async fn resolve_credential(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
    id: &str,
    key: &[u8; 32],
) -> Result<ResolvedMcpCredential> {
    let active = get_user_by_id(pool, user_id)
        .await?
        .is_some_and(|user| user.active);
    if !active
        || get_workspace_user(pool, workspace_id, user_id)
            .await?
            .is_none()
    {
        return Err(not_found());
    }
    let (endpoint, auth_kind, credential_mode, encrypted, needs_sign_in): (
        String,
        String,
        String,
        Option<String>,
        Option<bool>,
    ) = db_fetch_optional!(
        pool,
        (String, String, String, Option<String>, Option<bool>),
        "SELECT c.endpoint, c.auth_kind, c.credential_mode, s.encrypted_secret, s.needs_sign_in FROM mcp_connections c LEFT JOIN mcp_connection_credentials s ON s.connection_id = c.connection_id AND ((c.credential_mode = 'shared' AND s.user_id IS NULL) OR (c.credential_mode = 'private' AND s.user_id = $3)) WHERE c.connection_id = $1 AND c.workspace_id = $2",
        id,
        workspace_id,
        user_id
    )?
    .ok_or_else(not_found)?;
    let credential = encrypted
        .map(|encrypted| {
            Ok::<_, Error>(McpCredential {
                secret: McpSecret(crate::encryption::decrypt(&encrypted, key)?),
                needs_sign_in: needs_sign_in.unwrap_or_default(),
            })
        })
        .transpose()?;
    Ok(ResolvedMcpCredential {
        endpoint,
        auth_kind: parse_auth_kind(&auth_kind)?,
        credential_mode: parse_credential_mode(&credential_mode)?,
        credential,
    })
}

#[cfg(test)]
mod tests;
