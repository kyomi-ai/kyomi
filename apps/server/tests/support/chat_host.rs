// SPDX-License-Identifier: AGPL-3.0-or-later

//! A local-agent host that knows exactly one chat binding token.

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};

pub const TOKEN: &str = "binding-token-for-the-test-chat";

/// A host that knows exactly one binding token.
pub struct OneChatHost {
    pub session_id: String,
}

#[async_trait::async_trait]
impl LocalAgentHost for OneChatHost {
    fn resolve_chat_binding(&self, token: &str) -> Option<String> {
        (token == TOKEN).then(|| self.session_id.clone())
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        // These tests only exercise the chat binding; no turn is ever run.
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        ChatBackend::Kyomi
    }

    async fn settings(&self) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentSettings> {
        Ok(kyomi_types::local_agent::LocalAgentSettings {
            selected: self.selected_backend(),
            agents: Vec::new(),
            shell_env_error: None,
            selection_explicit: false,
        })
    }

    async fn update_settings(
        &self,
        _update: kyomi_types::local_agent::LocalAgentSettingsUpdate,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn check_agent(
        &self,
        _agent_id: &str,
        _recapture_env: bool,
    ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentCheckResult> {
        Err(kyomi_core::Error::NotImplemented(
            "test host does not check agents".into(),
        ))
    }

    async fn authenticate_agent(
        &self,
        _agent_id: &str,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
        Err(kyomi_core::Error::NotImplemented(
            "test host does not authenticate agents".into(),
        ))
    }

    async fn release(
        &self,
        session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<kyomi_agent::local_agent::ReleaseHold> {
        Ok(kyomi_agent::local_agent::ReleaseHold::noop(session_id))
    }

    async fn commit_release(
        &self,
        mut hold: kyomi_agent::local_agent::ReleaseHold,
    ) -> kyomi_core::Result<()> {
        hold.disarm();
        Ok(())
    }

    async fn reopen_for_new_chat(&self, _session_id: &str) {}

    async fn restart(
        &self,
        _session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn authenticate(
        &self,
        _session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    fn pending_permissions(
        &self,
        _session_id: &str,
    ) -> Vec<kyomi_types::local_agent::PermissionRequestView> {
        Vec::new()
    }

    async fn answer_permission(
        &self,
        _session_id: &str,
        _request_id: &str,
        _option_id: &str,
    ) -> kyomi_core::Result<()> {
        Err(kyomi_core::Error::NotFound(
            "Permission request not found".into(),
        ))
    }

    async fn agent_options(
        &self,
        _request: kyomi_agent::local_agent::AgentOptionsRequest,
        _start: bool,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        Err(kyomi_core::Error::NotImplemented(
            "test host has no agent options".into(),
        ))
    }

    async fn set_agent_option(
        &self,
        _request: kyomi_agent::local_agent::AgentOptionsRequest,
        _kind: kyomi_types::local_agent::AgentOptionKind,
        _value: String,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        Err(kyomi_core::Error::NotImplemented(
            "test host has no agent options".into(),
        ))
    }

    async fn shutdown(&self, _deadline: std::time::Duration) {}
}
