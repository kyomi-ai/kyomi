// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP connections a workspace admin defines, and their stored credentials.
//!
//! A connection belongs to a workspace, like a datasource. Managing it needs
//! [`Permission::ManageDatasources`]; every member may list and read it and, in
//! private mode, store their own token. No return value carries a secret.
//! Outbound calls get their header from
//! [`McpAuthorizer`](crate::mcp_connection_oauth::McpAuthorizer), which renews
//! an expiring OAuth token first.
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

const UPSERT_SHARED: &str = "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret, needs_sign_in) VALUES ($1, $2, $3, FALSE) ON CONFLICT (connection_id) WHERE user_id IS NULL DO UPDATE SET encrypted_secret = excluded.encrypted_secret, needs_sign_in = FALSE, refresh_claim = NULL, refresh_claim_expires_at = NULL, refresh_failure = NULL";
const UPSERT_USER: &str = "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret, needs_sign_in) VALUES ($1, $2, $3, FALSE) ON CONFLICT (connection_id, user_id) WHERE user_id IS NOT NULL DO UPDATE SET encrypted_secret = excluded.encrypted_secret, needs_sign_in = FALSE, refresh_claim = NULL, refresh_claim_expires_at = NULL, refresh_failure = NULL";

/// Joins to `mcp_connections c` the credential row the user at `$user` would
/// use: the shared one, or their own in private mode.
macro_rules! credential_join {
    ($user:literal) => {
        concat!(
            "LEFT JOIN mcp_connection_credentials s ON s.connection_id = c.connection_id AND ((c.credential_mode = 'shared' AND s.user_id IS NULL) OR (c.credential_mode = 'private' AND s.user_id = ",
            $user,
            "))"
        )
    };
}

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

pub(crate) fn workspace(auth: &AuthUser) -> Result<&str> {
    auth.workspace
        .workspace_id
        .as_deref()
        .ok_or_else(|| Error::Forbidden("an active workspace is required".into()))
}

pub(crate) fn require_manage(auth: &AuthUser) -> Result<&str> {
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
    let mut canonical = url.to_string();
    // `Url` writes a root address as `https://host/`. A server's OAuth resource
    // is compared exactly, so keep the spelling that was typed.
    if url.path() == "/" && !value.trim_end_matches(|c: char| c <= ' ').ends_with('/') {
        canonical.pop();
    }
    Ok(canonical)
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

/// Remove the caller's own token, and their pending sign-in with it, so a code
/// exchange already under way stores nothing. Removing one that was never set is
/// not an error.
pub async fn clear_own_token(pool: &DbPool, auth: &AuthUser, id: &str) -> Result<()> {
    let workspace_id = workspace(auth)?;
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
        sqlx::query("DELETE FROM mcp_connection_credentials WHERE connection_id = $1 AND user_id = $2")
            .bind(id)
            .bind(&auth.user_id)
            .execute(&mut *tx)
            .await?;
        // A pending shared sign-in is not the caller's own.
        sqlx::query("DELETE FROM mcp_auth_transactions WHERE connection_id = $1 AND user_id = $2 AND EXISTS (SELECT 1 FROM mcp_connections WHERE connection_id = $1 AND credential_mode = 'private')")
            .bind(id)
            .bind(&auth.user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    });
    Ok(())
}

/// A deactivated user, or one who is not an active member of the workspace,
/// gets the same answer as a connection that does not exist.
pub(crate) async fn require_active_member(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<()> {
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
    Ok(())
}

/// The id and credential mode of the connection `slug` names in
/// `workspace_id`, which is how agents and charts name one.
pub(crate) async fn connection_by_slug(
    pool: &DbPool,
    workspace_id: &str,
    slug: &str,
) -> Result<Option<(String, McpCredentialMode)>> {
    let row = db_fetch_optional!(
        pool,
        (String, String),
        "SELECT connection_id, credential_mode FROM mcp_connections WHERE workspace_id = $1 AND slug = $2",
        workspace_id,
        slug
    )?;
    row.map(|(id, mode)| Ok((id, parse_credential_mode(&mode)?)))
        .transpose()
}

/// Whether `workspace_id` has any MCP connection, which is what puts the MCP
/// tools in an agent run or a `/mcp` request.
pub async fn workspace_has_connections(pool: &DbPool, workspace_id: &str) -> Result<bool> {
    let row = db_fetch_optional!(
        pool,
        (String,),
        "SELECT connection_id FROM mcp_connections WHERE workspace_id = $1 LIMIT 1",
        workspace_id
    )?;
    Ok(row.is_some())
}

/// A connection as the person using it sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsableConnection {
    pub slug: String,
    pub name: String,
    pub credential_mode: McpCredentialMode,
    /// Whether a call by this user has what it needs to authenticate.
    pub signed_in: bool,
}

/// The connections of `workspace_id`, by name, and whether `user_id` is signed
/// in to each.
pub async fn usable_connections(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<Vec<UsableConnection>> {
    require_active_member(pool, workspace_id, user_id).await?;
    let rows = db_fetch_all!(
        pool,
        (String, String, String, String, Option<bool>),
        concat!(
            "SELECT c.slug, c.name, c.auth_kind, c.credential_mode, s.needs_sign_in FROM mcp_connections c ",
            credential_join!("$2"),
            " WHERE c.workspace_id = $1 ORDER BY c.name"
        ),
        workspace_id,
        user_id
    )?;
    rows.into_iter()
        .map(|(slug, name, auth_kind, credential_mode, needs_sign_in)| {
            Ok(UsableConnection {
                signed_in: parse_auth_kind(&auth_kind)? == McpAuthKind::None
                    || needs_sign_in == Some(false),
                credential_mode: parse_credential_mode(&credential_mode)?,
                slug,
                name,
            })
        })
        .collect()
}

/// A connection and the credential row `user_id` acting in `workspace_id` would
/// use, still encrypted: the shared one, or their own in private mode.
pub(crate) struct StoredConnection {
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
    pub credential: Option<StoredCredential>,
}

/// One credential row. The ciphertext identifies its content: every write
/// encrypts with a fresh random nonce.
pub(crate) struct StoredCredential {
    pub encrypted_secret: String,
    pub needs_sign_in: bool,
    /// The refresh in flight, or the last one that failed.
    pub refresh_claim: Option<String>,
    /// When another caller may take the claim over; `None` once it has ended.
    pub refresh_claim_expires_at: Option<i64>,
    pub refresh_failure: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StoredRow {
    endpoint: String,
    auth_kind: String,
    credential_mode: String,
    encrypted_secret: Option<String>,
    needs_sign_in: Option<bool>,
    refresh_claim: Option<String>,
    refresh_claim_expires_at: Option<i64>,
    refresh_failure: Option<String>,
}

/// A deactivated user, or one who is not an active member of the workspace,
/// reads nothing.
pub(crate) async fn stored_connection(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
    id: &str,
) -> Result<StoredConnection> {
    require_active_member(pool, workspace_id, user_id).await?;
    let row = db_fetch_optional!(
        pool,
        StoredRow,
        concat!(
            "SELECT c.endpoint, c.auth_kind, c.credential_mode, s.encrypted_secret, s.needs_sign_in, s.refresh_claim, s.refresh_claim_expires_at, s.refresh_failure FROM mcp_connections c ",
            credential_join!("$3"),
            " WHERE c.connection_id = $1 AND c.workspace_id = $2"
        ),
        id,
        workspace_id,
        user_id
    )?
    .ok_or_else(not_found)?;
    Ok(StoredConnection {
        auth_kind: parse_auth_kind(&row.auth_kind)?,
        credential_mode: parse_credential_mode(&row.credential_mode)?,
        endpoint: row.endpoint,
        credential: row.encrypted_secret.map(|encrypted_secret| StoredCredential {
            encrypted_secret,
            needs_sign_in: row.needs_sign_in.unwrap_or_default(),
            refresh_claim: row.refresh_claim,
            refresh_claim_expires_at: row.refresh_claim_expires_at,
            refresh_failure: row.refresh_failure,
        }),
    })
}

/// The credential a refresh started from: which row, and the exact secret.
#[derive(Clone)]
pub(crate) struct RefreshTarget {
    pub connection_id: String,
    pub endpoint: String,
    /// The owner's user id, or empty for the shared credential.
    pub owner: String,
    pub encrypted_secret: String,
    /// The claim on the row when it was read, or empty.
    pub previous_claim: String,
    pub claim: String,
}

/// Claim the right to refresh `target` until `expires_at`. It fails if the
/// secret is no longer stored, needs a new sign-in, another refresh holds a
/// claim that has not expired, or one was claimed since the row was read. One
/// statement: no lock outlives it.
pub(crate) async fn claim_refresh(
    pool: &DbPool,
    target: &RefreshTarget,
    expires_at: i64,
) -> Result<bool> {
    Ok(db_execute!(
        pool,
        "UPDATE mcp_connection_credentials SET refresh_claim = $1, refresh_claim_expires_at = $2, refresh_failure = NULL WHERE connection_id = $3 AND COALESCE(user_id, '') = $4 AND encrypted_secret = $5 AND needs_sign_in = FALSE AND (refresh_claim_expires_at IS NULL OR refresh_claim_expires_at <= $6) AND COALESCE(refresh_claim, '') = $7",
        &target.claim,
        expires_at,
        &target.connection_id,
        &target.owner,
        &target.encrypted_secret,
        chrono::Utc::now().timestamp(),
        &target.previous_claim
    )?
    .rows_affected()
        == 1)
}

/// What a finished refresh does to the credential it started from.
pub(crate) enum RefreshWrite<'a> {
    /// The new secret. Needs only the old one to still be stored: a refresh
    /// that outlived its claim still holds the newest tokens.
    Store(&'a str),
    /// The provider rejected the refresh token. Needs the claim too, so that a
    /// late answer cannot mark a credential another refresh is working on.
    NeedsSignIn,
}

/// Apply a refresh result under the lock on the connection row. `false`: the
/// sign-out, change, delete or newer credential that got there first wins.
pub(crate) async fn finish_refresh(
    pool: &DbPool,
    target: &RefreshTarget,
    write: RefreshWrite<'_>,
) -> Result<bool> {
    let written = db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query("UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND endpoint = $2 AND auth_kind = 'oauth'")
            .bind(&target.connection_id).bind(&target.endpoint)
            .execute(&mut *tx).await?.rows_affected();
        let mut written = 0;
        if locked == 1 {
            let query = match write {
                RefreshWrite::Store(secret) => sqlx::query("UPDATE mcp_connection_credentials SET encrypted_secret = $4, needs_sign_in = FALSE, refresh_claim = NULL, refresh_claim_expires_at = NULL, refresh_failure = NULL WHERE connection_id = $1 AND COALESCE(user_id, '') = $2 AND encrypted_secret = $3")
                    .bind(&target.connection_id).bind(&target.owner).bind(&target.encrypted_secret).bind(secret),
                RefreshWrite::NeedsSignIn => sqlx::query("UPDATE mcp_connection_credentials SET needs_sign_in = TRUE, refresh_claim = NULL, refresh_claim_expires_at = NULL, refresh_failure = NULL WHERE connection_id = $1 AND COALESCE(user_id, '') = $2 AND encrypted_secret = $3 AND refresh_claim = $4")
                    .bind(&target.connection_id).bind(&target.owner).bind(&target.encrypted_secret).bind(&target.claim),
            };
            written = query.execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
        }
        Ok::<u64, Error>(written)
    })?;
    Ok(written == 1)
}

/// End a claim whose refresh failed without changing the credential. The claim
/// id stays with `failure`, so the callers waiting on it learn why.
pub(crate) async fn end_failed_refresh(
    pool: &DbPool,
    target: &RefreshTarget,
    failure: &str,
) -> Result<()> {
    db_execute!(
        pool,
        "UPDATE mcp_connection_credentials SET refresh_claim_expires_at = NULL, refresh_failure = $1 WHERE connection_id = $2 AND COALESCE(user_id, '') = $3 AND encrypted_secret = $4 AND refresh_claim = $5",
        failure,
        &target.connection_id,
        &target.owner,
        &target.encrypted_secret,
        &target.claim
    )?;
    Ok(())
}

/// A sign-in round trip about to start. `state_hash` identifies it; the payload
/// (PKCE verifier and client credentials) is already encrypted.
pub(crate) struct NewSignIn<'a> {
    pub state_hash: &'a str,
    pub issuer: &'a str,
    pub resource: &'a str,
    pub redirect_uri: &'a str,
    pub encrypted_payload: &'a str,
    pub expires_at: i64,
}

/// A stored sign-in that has not been used and has not expired.
#[derive(sqlx::FromRow)]
pub(crate) struct PendingSignIn {
    pub connection_id: String,
    pub endpoint: String,
    pub issuer: String,
    pub resource: String,
    pub redirect_uri: String,
    pub credential_mode: String,
    pub encrypted_payload: String,
}

/// Record `user_id`'s sign-in to `connection` as it was read. It replaces the
/// pending sign-in for the same credential (the shared one, or the user's own),
/// so an older callback can no longer store anything. A connection whose
/// address, mode or authentication kind has changed since is refused.
pub(crate) async fn begin_sign_in(
    pool: &DbPool,
    connection: &McpConnection,
    user_id: &str,
    sign_in: NewSignIn<'_>,
) -> Result<()> {
    let id = &connection.connection_id;
    db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query("UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND workspace_id = $2 AND endpoint = $3 AND credential_mode = $4 AND auth_kind = 'oauth'")
            .bind(id).bind(&connection.workspace_id).bind(&connection.endpoint).bind(connection.credential_mode.as_str())
            .execute(&mut *tx).await?.rows_affected();
        if locked != 1 {
            return Err(Error::Conflict(
                "the MCP connection changed; reload and sign in again".into(),
            ));
        }
        let shared = connection.credential_mode == McpCredentialMode::Shared;
        sqlx::query("DELETE FROM mcp_auth_transactions WHERE connection_id = $1 AND ($2 OR user_id = $3)")
            .bind(id).bind(shared).bind(user_id)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO mcp_auth_transactions (state_hash, connection_id, user_id, endpoint, issuer, resource, redirect_uri, encrypted_payload, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")
            .bind(sign_in.state_hash).bind(id).bind(user_id).bind(&connection.endpoint)
            .bind(sign_in.issuer).bind(sign_in.resource).bind(sign_in.redirect_uri)
            .bind(sign_in.encrypted_payload).bind(sign_in.expires_at)
            .execute(&mut *tx).await?;
        tx.commit().await?;
    });
    Ok(())
}

/// The sign-in `user_id` started in `workspace_id`, if it is still usable.
pub(crate) async fn pending_sign_in(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
    state_hash: &str,
) -> Result<Option<PendingSignIn>> {
    Ok(db_fetch_optional!(
        pool,
        PendingSignIn,
        "SELECT t.connection_id, t.endpoint, t.issuer, t.resource, t.redirect_uri, c.credential_mode, t.encrypted_payload FROM mcp_auth_transactions t JOIN mcp_connections c ON c.connection_id = t.connection_id AND c.endpoint = t.endpoint AND c.auth_kind = 'oauth' WHERE t.state_hash = $1 AND t.user_id = $2 AND c.workspace_id = $3 AND t.claimed = FALSE AND t.expires_at > $4",
        state_hash,
        user_id,
        workspace_id,
        chrono::Utc::now().timestamp()
    )?)
}

/// Take a sign-in for one code exchange. Only the first caller succeeds. The row
/// stays until [`complete_sign_in`] stores the credential, so that a change to
/// the connection can still cancel it.
pub(crate) async fn claim_sign_in(pool: &DbPool, state_hash: &str) -> Result<bool> {
    Ok(db_execute!(
        pool,
        "UPDATE mcp_auth_transactions SET claimed = TRUE WHERE state_hash = $1 AND claimed = FALSE AND expires_at > $2",
        state_hash,
        chrono::Utc::now().timestamp()
    )?
    .rows_affected()
        == 1)
}

/// Store the credential of a claimed sign-in and consume its row, in one
/// transaction under the lock on the connection row. A changed address, mode or
/// authentication kind has deleted the row, so nothing is stored.
pub(crate) async fn complete_sign_in(
    pool: &DbPool,
    sign_in: &PendingSignIn,
    user_id: &str,
    state_hash: &str,
    encrypted_secret: &str,
) -> Result<()> {
    let id = &sign_in.connection_id;
    let changed = || {
        Error::Conflict("the MCP connection or sign-in changed; reload and sign in again".into())
    };
    db_with_pool!(pool, |p| {
        let mut tx = p.begin().await?;
        let locked = sqlx::query("UPDATE mcp_connections SET name = name WHERE connection_id = $1 AND endpoint = $2 AND auth_kind = 'oauth'")
            .bind(id).bind(&sign_in.endpoint)
            .execute(&mut *tx).await?.rows_affected();
        if locked != 1 {
            return Err(changed());
        }
        let member: Option<(String,)> = sqlx::query_as("SELECT u.user_id FROM users u JOIN workspace_users m ON m.user_id = u.user_id JOIN mcp_connections c ON c.workspace_id = m.workspace_id WHERE c.connection_id = $1 AND u.user_id = $2 AND u.active = TRUE AND m.active = TRUE")
            .bind(id).bind(user_id)
            .fetch_optional(&mut *tx).await?;
        if member.is_none() {
            return Err(changed());
        }
        let consumed = sqlx::query("DELETE FROM mcp_auth_transactions WHERE state_hash = $1 AND connection_id = $2 AND user_id = $3")
            .bind(state_hash).bind(id).bind(user_id)
            .execute(&mut *tx).await?.rows_affected();
        if consumed != 1 {
            return Err(changed());
        }
        let (mode,): (String,) = sqlx::query_as(
            "SELECT credential_mode FROM mcp_connections WHERE connection_id = $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let (upsert, owner) = match parse_credential_mode(&mode)? {
            McpCredentialMode::Shared => (UPSERT_SHARED, None),
            McpCredentialMode::Private => (UPSERT_USER, Some(user_id)),
        };
        sqlx::query(upsert)
            .bind(id)
            .bind(owner)
            .bind(encrypted_secret)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    });
    Ok(())
}

/// Remove sign-ins that can no longer complete.
pub async fn delete_expired_sign_ins(pool: &DbPool) -> Result<u64> {
    Ok(db_execute!(
        pool,
        "DELETE FROM mcp_auth_transactions WHERE expires_at < $1",
        chrono::Utc::now().timestamp()
    )?
    .rows_affected())
}

#[cfg(test)]
pub(crate) mod tests;
