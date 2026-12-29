// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server function for user context — replaces React's AuthContext,
//! CapabilitiesContext, and SystemConfigContext with a single RPC call.
//!
//! Every settings tab uses this for permission-based visibility and feature
//! gating. `permissions` (KYO-189 P2) is the computed capability set from
//! `kyomi_auth::permissions::permissions_for` — UI surfaces call
//! `UserContext::can` / `use_permissions().can`. The raw `workspace_roles`
//! list was removed from this DTO in KYO-189 P3: with no role strings on the
//! wire, gating a UI surface on a role literal is no longer possible, only
//! `can(Permission::X)` is.

use std::collections::HashMap;

use kyomi_types::Permission;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(feature = "ssr")]
use super::{extract_auth_allow_lapsed, extract_context, AuthenticatedContext, IntoServerFnErrorCore};

/// Combined user, workspace, and capability context.
///
/// Replaces three separate React contexts (AuthContext, CapabilitiesContext,
/// SystemConfigContext) with a single server function call. Every settings
/// tab reads this via Leptos context for role-based visibility decisions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserContext {
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub is_owner: bool,
    /// Subscription status: "trialing", "active", "past_due", "cancelled".
    pub subscription_status: String,
    pub is_personal_mode: bool,
    pub is_self_hosted: bool,
    /// Whether billing UI should be shown. Convenience field that mirrors
    /// `capabilities["billing_enabled"]` — duplicated here so callers can
    /// check billing gating without reaching into the capabilities map.
    pub billing_enabled: bool,
    /// Whether this workspace must pay before continuing to use the app.
    ///
    /// Read from `auth.workspace.billing_lapsed` — the single computation
    /// site (`kyomi_core::capability::is_billing_lapsed`, via the `AuthUser`
    /// extractor) `SidebarUser.billing_lapsed` (KYO-805) also reads. Never
    /// re-derive this from `subscription_status` here; see
    /// `SidebarUser::billing_lapsed`'s doc comment for why a naive status
    /// match gets scheduled-cancellation grace periods wrong. Always
    /// `false` outside SaaS mode (KYO-806).
    pub billing_lapsed: bool,
    /// Feature flags — boolean capabilities keyed by name.
    pub capabilities: HashMap<String, bool>,
    /// User's chart color palette preference (e.g. "balanced", "vibrant", "accessible").
    pub chart_palette: String,
    /// Whether this build has a local coding-agent host (desktop only). The
    /// Settings → AI backend card, the "Answering with" label and the chat
    /// error controls render only when this is true (design §10).
    pub local_agents_available: bool,
    /// The set of capabilities the user holds in their active workspace,
    /// computed server-side by the same `kyomi_auth::permissions::permissions_for`
    /// every backend authorization gate calls (KYO-189 P1/P2). The client
    /// never derives this itself — it only ever reads what the server sent.
    /// UI surfaces should gate on `can(Permission::X)`, not on `is_owner`
    /// directly — there is no raw role list on this DTO to gate on instead
    /// (KYO-189 P3 removed `workspace_roles`).
    pub permissions: Vec<Permission>,
}

impl UserContext {
    /// Whether the user holds `permission` in their active workspace.
    ///
    /// Reads the server-computed `permissions` set — the single source of
    /// truth shipped by `get_user_context` (KYO-189 P2). This is the only
    /// authorization check exposed on `UserContext`: there is no
    /// `workspace_roles` field to re-derive admin/owner status from (KYO-189
    /// P3), so the client agrees with whatever the corresponding server
    /// fn's `ac.require(Permission::X, ...)` actually enforces.
    pub fn can(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }
}

/// Load the authenticated user's full context: identity, workspace, and capabilities.
///
/// This is called once at the settings shell level and provided via Leptos context
/// so all settings tabs can read it without re-fetching.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_user_context() -> Result<UserContext, ServerFnError> {
    // lint-allow: server-fn-callouts=this fn's entire purpose is aggregating workspace/capability/permission context from several kyomi_auth services into one RPC (see module doc) — it has no REST counterpart to drift from, so Rule B's drift rationale does not apply
    //
    // extract_auth_allow_lapsed() (KYO-805): a lapsed workspace still needs
    // its own UserContext — the sidebar, nav, and the billing settings page
    // that lets the owner fix the lapse all read it, and it's how the
    // client learns is_owner/permissions in the first place.
    let auth = extract_auth_allow_lapsed().await?;
    let ctx = extract_context()?;

    let workspace_id = auth.workspace.workspace_id.as_deref();

    // Compute capabilities from the workspace.
    let capabilities = if ctx.config.self_hosted {
        kyomi_core::capability::compute_capabilities_self_hosted()
    } else if let Some(ws_id) = workspace_id {
        let workspace =
            kyomi_auth::workspace_service::get_workspace_full(&ctx.db, ws_id)
                .await
                .into_sfn_core()?
                .ok_or_else(|| ServerFnError::new("Workspace not found"))?;

        kyomi_core::capability::compute_capabilities(&workspace)
    } else {
        // No workspace in SaaS mode — return minimal free-tier defaults.
        // Do NOT use compute_capabilities_self_hosted here; that grants
        // enterprise permissions to unauthenticated-workspace SaaS users.
        kyomi_core::capability::compute_capabilities_free_tier()
    };

    // Flatten Capabilities struct into a HashMap<String, bool> for the frontend.
    let mut caps_map = build_capabilities_map(&capabilities);

    // Runtime checks that aren't part of the static Capabilities struct.
    // Read by ChatPage to gate the personal-mode-no-LLM empty state.

    // email_configured: whether this server can send watch alert emails.
    caps_map.insert("email_configured".into(), ctx.config.can_send_email());

    // llm_configured: whether an LLM API key is configured (personal mode).
    caps_map.insert("llm_configured".into(), ctx.config.llm_configured());

    // billing_enabled: true when Stripe is configured AND not self-hosted.
    // Matches the Capabilities struct's billing_enabled field.
    let billing_enabled = capabilities.billing_enabled;

    // Read user's chart palette preference from chartml_config JSON.
    // Post-KYO-129 Part 2 migration the DB stores the flat shape; legacy
    // rows predating the migration may still be nested, and the shared
    // extractor handles both for defence in depth.
    // See kyomi_auth::user_service::get_user_palette_name.
    let chart_palette = kyomi_auth::user_service::get_user_palette_name(&ctx.db, &auth.user_id).await;

    // Single source of truth for client-side permission gating (KYO-189 P2):
    // computed by the exact same mapping every backend server fn's
    // `ac.require(Permission::X, ...)` calls. The client receives the result
    // of this computation — it never re-derives permissions from roles.
    let permissions: Vec<Permission> =
        kyomi_auth::permissions::permissions_for(&auth).into_iter().collect();

    Ok(UserContext {
        user_id: auth.user_id,
        email: auth.email,
        name: auth.name,
        workspace_id: auth.workspace.workspace_id,
        workspace_name: auth.workspace.workspace_name,
        is_owner: auth.workspace.is_owner,
        subscription_status: auth.workspace.subscription_status.to_string(),
        is_personal_mode: ctx.config.is_personal(),
        is_self_hosted: ctx.config.self_hosted,
        billing_enabled,
        billing_lapsed: auth.workspace.billing_lapsed,
        local_agents_available: ctx.local_agents.is_some(),
        capabilities: caps_map,
        chart_palette,
        permissions,
    })
}

/// Whether chat has anything to ask about. The chat page reads this as a query
/// of its own, not as part of [`UserContext`], so refetching it when a source
/// is added or removed redraws nothing else (KYO-1061).
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_chat_has_sources() -> Result<bool, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    // A failed lookup is an error, not "nothing connected": the page asks
    // again while someone may be typing, and must not take the message box away.
    has_chat_sources(ac.db(), &ac.ws_id).await.into_sfn_core()
}

/// Whether `workspace_id` has an active datasource or an MCP connection. The
/// MCP half is the check that gives an agent run the MCP tools
/// (`register_mcp_tools`), so chat opens exactly when the agent has them.
#[cfg(feature = "ssr")]
async fn has_chat_sources(db: &kyomi_core::DbPool, workspace_id: &str) -> kyomi_core::Result<bool> {
    Ok(
        kyomi_auth::datasource_service::workspace_has_datasources(db, workspace_id).await?
            || kyomi_auth::mcp_connection_service::workspace_has_connections(db, workspace_id)
                .await?,
    )
}

/// Convert the Capabilities struct into a HashMap<String, bool> for the frontend.
#[cfg(feature = "ssr")]
fn build_capabilities_map(caps: &kyomi_core::capability::Capabilities) -> HashMap<String, bool> {
    HashMap::from([
        ("ai_chat_enabled".into(), caps.ai_chat_enabled),
        ("billing_enabled".into(), caps.billing_enabled),
        ("credits_exhausted".into(), caps.credits_exhausted),
    ])
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    /// Minimal `UserContext` for tests. `is_owner` and `permissions` are the
    /// only fields that vary between authorization test cases — there is no
    /// `workspace_roles` to vary anymore (removed in KYO-189 P3).
    fn base_user_context() -> UserContext {
        UserContext {
            user_id: "user-1".to_string(),
            email: "user@example.com".to_string(),
            name: None,
            workspace_id: Some("ws-1".to_string()),
            workspace_name: Some("Test Workspace".to_string()),
            is_owner: false,
            subscription_status: "active".to_string(),
            is_personal_mode: false,
            is_self_hosted: false,
            billing_enabled: false,
            billing_lapsed: false,
            local_agents_available: false,
            capabilities: HashMap::new(),
            chart_palette: "balanced".to_string(),
            permissions: Vec::new(),
        }
    }

    /// Minimal `UserContext` for `can()` tests — only `permissions` varies.
    fn user_context_with_permissions(permissions: &[Permission]) -> UserContext {
        UserContext {
            permissions: permissions.to_vec(),
            ..base_user_context()
        }
    }

    #[test]
    fn can_true_when_permission_present() {
        let ctx = user_context_with_permissions(&[Permission::ManageTeam]);
        assert!(ctx.can(Permission::ManageTeam));
    }

    #[test]
    fn can_false_when_permission_absent() {
        let ctx = user_context_with_permissions(&[Permission::ManageTeam]);
        assert!(!ctx.can(Permission::ManageDatasources));
    }

    #[test]
    fn build_capabilities_map_includes_all_boolean_flags() {
        let caps = kyomi_core::capability::compute_capabilities_self_hosted();
        let map = build_capabilities_map(&caps);

        assert_eq!(map.len(), 3);
        assert!(map["ai_chat_enabled"]);
        assert!(!map["billing_enabled"]); // self-hosted has no billing
        assert!(!map["credits_exhausted"]);
    }

    /// Chat needs something to ask about: a datasource or an MCP connection,
    /// in any combination (KYO-1061).
    #[tokio::test]
    async fn has_chat_sources_counts_datasources_and_mcp_connections() {
        use kyomi_test_db::{seed_user, seed_workspace, sqlite_pool, test_pool};

        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "owner", "owner@test.local").await;
        for (workspace_id, datasource, mcp) in [
            ("ws-neither", false, false),
            ("ws-datasource", true, false),
            ("ws-mcp", false, true),
            ("ws-both", true, true),
        ] {
            seed_workspace(sq, workspace_id, "owner").await;
            if datasource {
                sqlx::query(
                    "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
                     VALUES ($1, $2, 'Warehouse', 'postgres', 'warehouse')",
                )
                .bind(format!("ds-{workspace_id}"))
                .bind(workspace_id)
                .execute(sq)
                .await
                .expect("insert datasource");
            }
            if mcp {
                sqlx::query(
                    "INSERT INTO mcp_connections (connection_id, workspace_id, name, slug, \
                     endpoint, auth_kind, credential_mode) VALUES ($1, $2, 'Tracker', 'tracker', \
                     'https://tracker.example.com/mcp', 'oauth', 'private')",
                )
                .bind(format!("mcp-{workspace_id}"))
                .bind(workspace_id)
                .execute(sq)
                .await
                .expect("insert mcp connection");
            }

            let found = has_chat_sources(&db, workspace_id).await.expect("lookup");
            assert_eq!(found, datasource || mcp, "{workspace_id}");
        }
    }

    #[test]
    fn build_capabilities_map_reflects_disabled_features() {
        // Self-hosted should have billing disabled.
        let caps = kyomi_core::capability::compute_capabilities_self_hosted();
        let map = build_capabilities_map(&caps);

        assert!(!map["billing_enabled"]);
        assert!(!map["credits_exhausted"]);
    }
}
