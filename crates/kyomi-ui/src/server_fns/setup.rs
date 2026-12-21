// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server functions for the desktop guided-setup checklist (KYO-1029).
//!
//! Item status is derived from real state on every load; only the workspace's
//! `completed` and `dismissed` choices live in `workspaces.setup_state`.

use leptos::prelude::*;
#[cfg(feature = "ssr")]
use kyomi_types::local_agent::ChatBackend;
use serde::{Deserialize, Serialize};

#[cfg(feature = "ssr")]
use super::{AuthenticatedContext, IntoServerFnErrorCore};

/// Whether `/` should stay on the setup checklist and the sidebar should show
/// its Setup entry. Personal mode only, until completed or dismissed.
#[cfg(feature = "ssr")]
pub(crate) async fn setup_redirect_required(
    config: &kyomi_core::Config,
    db: &kyomi_core::DbPool,
    workspace_id: Option<&str>,
) -> Result<bool, ServerFnError> {
    if !config.is_personal() {
        return Ok(false);
    }
    match workspace_id {
        Some(ws_id) => Ok(
            kyomi_auth::workspace_service::get_workspace_setup_state(db, ws_id)
                .await
                .into_sfn_core()?
                .requires_setup_redirect(),
        ),
        None => Ok(false),
    }
}

/// Derived guided-setup checklist plus the stored completed/dismissed flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupChecklist {
    /// True only in the desktop's personal mode. Hosted/self-hosted builds
    /// show no Chat agent item and `/` never redirects to `/setup`.
    pub personal_mode: bool,
    /// A local agent is selected and its Check passes.
    pub chat_agent_done: bool,
    /// At least one active datasource exists.
    pub data_done: bool,
    /// A chat has returned an answer (setup marked completed).
    pub try_it_done: bool,
    /// Stored: the checklist was completed by a chat answer.
    pub completed: bool,
    /// Stored: the user dismissed the checklist.
    pub dismissed: bool,
}

/// Return the derived checklist plus the stored flags for the current workspace.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_setup_checklist() -> Result<SetupChecklist, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let personal_mode = ac.ctx.config.is_personal();
    let state = if let Some(ws_id) = ac.auth.workspace.workspace_id.as_deref() {
        kyomi_auth::workspace_service::get_workspace_setup_state(ac.db(), ws_id)
            .await
            .into_sfn_core()?
    } else {
        kyomi_core::models::WorkspaceSetupState::default()
    };

    let data_done = !kyomi_auth::datasource_service::list_datasources(ac.db(), &ac.ws_id, false)
        .await
        .into_sfn_core()?
        .is_empty();

    // The checklist is non-blocking: an unreadable agents file or a failed
    // Check leaves only the Chat agent item not done, while the page still
    // renders its per-card error and the other items/dismissal stay usable.
    let mut chat_agent_done = false;
    if personal_mode
        && let Some(host) = ac.ctx.local_agents.as_ref()
    {
        match host.settings().await {
            Ok(settings) => {
                if let ChatBackend::LocalAgent(agent_id) = settings.selected {
                    match host.check_agent(&agent_id, false).await {
                        Ok(check) => chat_agent_done = check.passed,
                        Err(error) => {
                            tracing::warn!(%error, "setup checklist could not check the selected agent");
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "setup checklist could not read agent settings");
            }
        }
    }

    Ok(SetupChecklist {
        personal_mode,
        chat_agent_done,
        data_done,
        try_it_done: state.completed,
        completed: state.completed,
        dismissed: state.dismissed,
    })
}

/// Dismiss the setup checklist ("Skip for now"); it stays reachable from
/// Settings. Personal mode only.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn dismiss_setup() -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    if !ac.ctx.config.is_personal() {
        return Err(ServerFnError::new(
            "Setup checklist is only available in personal mode",
        ));
    }
    let ws_id = ac.auth.workspace.workspace_id.as_deref().ok_or_else(|| {
        ServerFnError::new("Workspace context required")
    })?;
    kyomi_auth::workspace_service::update_workspace_setup_state(ac.db(), ws_id, |state| {
        kyomi_core::models::WorkspaceSetupState {
            dismissed: true,
            ..state
        }
    })
    .await
    .into_sfn_core()?;
    Ok(())
}
