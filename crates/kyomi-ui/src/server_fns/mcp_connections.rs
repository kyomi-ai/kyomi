// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server functions for Settings → MCP connections.
//!
//! Every permission is enforced by the services these call
//! (`kyomi_auth::mcp_connection_service`, `mcp_connection_oauth`), never only
//! here or in the page. No response type has a field for a token or any other
//! secret.

use kyomi_types::mcp_connection::{
    McpAuthKind, McpConnectionUpdate, McpCredentialMode, NewMcpConnection,
};
use kyomi_types::mcp_connection_oauth::McpOAuthDiscovery;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(feature = "ssr")]
use super::{AuthenticatedContext, IntoServerFnErrorCore};
#[cfg(feature = "ssr")]
use kyomi_auth::mcp_connection_service as connections;
#[cfg(feature = "ssr")]
use kyomi_core::datasource_registry::Deployment;

/// A connection as the person looking at the page sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSettingsConnection {
    pub connection_id: String,
    pub name: String,
    pub slug: String,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
    /// Whether a call by this person has what it needs to authenticate.
    pub signed_in: bool,
    /// The stored sign-in can no longer be used.
    pub needs_sign_in_again: bool,
}

/// What the page shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSettings {
    /// Whether this person may add, change and delete connections and set the
    /// shared sign-in.
    pub can_manage: bool,
    pub connections: Vec<McpSettingsConnection>,
}

/// A connection just added.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpCreated {
    pub slug: String,
    /// The workspace had none before, so agents now have the MCP tools.
    pub first_in_workspace: bool,
}

/// What "Test" found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTestOutcome {
    /// How many tools the server lists.
    Tools(usize),
    /// Why they could not be listed. It can carry the server's own text, which
    /// is untrusted.
    Failed(String),
}

/// Tell connected `/mcp` clients that the tool list changed: the MCP tools
/// appear with a workspace's first connection and go with its last.
#[cfg(feature = "ssr")]
async fn tell_mcp_clients(ac: &AuthenticatedContext) {
    if let Some(sessions) = &ac.ctx.mcp_sessions {
        sessions.notify_tools_changed(&ac.ws_id).await;
    }
}

#[cfg(feature = "ssr")]
async fn has_connections(ac: &AuthenticatedContext) -> Result<bool, ServerFnError> {
    connections::workspace_has_connections(ac.db(), &ac.ws_id)
        .await
        .into_sfn_core()
}

#[cfg(feature = "ssr")]
fn deployment(ac: &AuthenticatedContext) -> Deployment {
    Deployment::from_config(&ac.ctx.config)
}

/// The workspace's connections and whether the caller is signed in to each.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn list_mcp_connections() -> Result<McpSettings, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let stored = connections::list_connections(ac.db(), &ac.auth)
        .await
        .into_sfn_core()?;
    let mine = connections::usable_connections(ac.db(), &ac.ws_id, &ac.auth.user_id)
        .await
        .into_sfn_core()?;
    let connections = stored
        .into_iter()
        .filter_map(|connection| {
            let usable = mine.iter().find(|usable| usable.slug == connection.slug)?;
            Some(McpSettingsConnection {
                signed_in: usable.signed_in,
                needs_sign_in_again: usable.needs_sign_in_again,
                connection_id: connection.connection_id,
                name: connection.name,
                slug: connection.slug,
                endpoint: connection.endpoint,
                auth_kind: connection.auth_kind,
                credential_mode: connection.credential_mode,
            })
        })
        .collect();
    Ok(McpSettings {
        can_manage: ac.has(kyomi_types::Permission::ManageDatasources),
        connections,
    })
}

#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient, input = server_fn::codec::Json)]
pub async fn create_mcp_connection(input: NewMcpConnection) -> Result<McpCreated, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let had_one = has_connections(&ac).await?;
    let created = connections::create_connection(ac.db(), &ac.auth, deployment(&ac), input)
        .await
        .into_sfn_core()?;
    if !had_one {
        tell_mcp_clients(&ac).await;
    }
    Ok(McpCreated {
        slug: created.slug,
        first_in_workspace: !had_one,
    })
}

#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient, input = server_fn::codec::Json)]
pub async fn update_mcp_connection(
    connection_id: String,
    input: McpConnectionUpdate,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    connections::update_connection(ac.db(), &ac.auth, deployment(&ac), &connection_id, input)
        .await
        .into_sfn_core()?;
    Ok(())
}

#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn delete_mcp_connection(connection_id: String) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    connections::delete_connection(ac.db(), &ac.auth, &connection_id)
        .await
        .into_sfn_core()?;
    if !has_connections(&ac).await? {
        tell_mcp_clients(&ac).await;
    }
    Ok(())
}

/// Store the token a connection is used with: the shared one on a shared
/// connection, the caller's own on a private one. `endpoint` is the address the
/// token was entered for.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient, input = server_fn::codec::Json)]
pub async fn set_mcp_token(
    connection_id: String,
    endpoint: String,
    token: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let key = ac.encryption_key()?;
    let connection = connections::get_connection(ac.db(), &ac.auth, &connection_id)
        .await
        .into_sfn_core()?;
    match connection.credential_mode {
        McpCredentialMode::Shared => {
            connections::set_shared_token(
                ac.db(),
                &ac.auth,
                &connection_id,
                &endpoint,
                &token,
                &key,
            )
            .await
        }
        McpCredentialMode::Private => {
            connections::set_own_token(ac.db(), &ac.auth, &connection_id, &endpoint, &token, &key)
                .await
        }
    }
    .into_sfn_core()
}

/// Remove the caller's own sign-in to a private connection.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn sign_out_mcp(connection_id: String) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    connections::clear_own_token(ac.db(), &ac.auth, &connection_id)
        .await
        .into_sfn_core()
}

/// List the connection's tools with the caller's credential.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn test_mcp_connection(slug: String) -> Result<McpTestOutcome, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let key = ac.encryption_key()?;
    let actor = kyomi_auth::mcp_call::McpActor {
        workspace_id: &ac.ws_id,
        user_id: &ac.auth.user_id,
    };
    let listed =
        kyomi_auth::mcp_call::list_mcp_tools(&ac.ctx.mcp, ac.db(), &key, actor, &slug).await;
    Ok(match listed {
        Ok(catalog) => McpTestOutcome::Tools(catalog.tools.len() + catalog.rejected.len()),
        Err(error) => McpTestOutcome::Failed(error.to_string()),
    })
}

/// Where signing in would send the caller and what it would ask for, shown
/// before they agree.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn discover_mcp_sign_in(
    connection_id: String,
) -> Result<McpOAuthDiscovery, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    kyomi_auth::mcp_connection_oauth::OAuthService::for_config(&ac.ctx.config)
        .into_sfn_core()?
        .discover(ac.db(), &ac.auth, &connection_id)
        .await
        .into_sfn_core()
}
