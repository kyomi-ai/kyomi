// SPDX-License-Identifier: AGPL-3.0-or-later

//! Local-agent permission requests: the pending per-chat records and the
//! mapping from ACP `session/request_permission` onto Kyomi's views and
//! timeline events (design §6.4).
//!
//! Nothing here chooses, defaults, times out or remembers an answer. The
//! request keeps the S3 [`PermissionRequest`] responder so the user's chosen
//! option id is sent back to the agent exactly as selected, and `cancelled`
//! is sent only when Kyomi stops the request (cancel, delete, process stop or
//! crash).

use agent_client_protocol::v1::schema::{
    ContentBlock, PermissionOption, PermissionOptionKind, RequestPermissionRequest,
    ToolCallContent,
};

use kyomi_agent::thinking::{AgentThinkingEvent, ThinkingEventType};
use kyomi_types::local_agent::{
    PermissionContent, PermissionOptionView, PermissionRequestView, PermissionToolCallView,
};

use crate::connection::PermissionRequest;
use crate::mapper::tool_kind_name;

/// Timeline outcome label when Kyomi cancels a pending permission request.
pub(crate) const CANCELLED_OUTCOME_LABEL: &str = "Cancelled";

/// One waiting permission request for a chat, with the responder that answers
/// it and the details needed to resolve the UI and timeline regardless of
/// which path (answer, cancel, delete, stop, crash) removes it.
pub(crate) struct PendingPermission {
    pub view: PermissionRequestView,
    pub request: PermissionRequest,
    pub tool_title: String,
    pub timestamp: String,
    pub seq: u64,
    pub user_id: String,
    pub workspace_id: String,
    pub message_id: Option<String>,
}

/// A change to the "Asked: <tool title>" timeline event. `outcome == None`
/// records the request as asked; `Some(label)` updates the same event with
/// the outcome ("Allowed once", "Rejected", "Cancelled", ...).
#[derive(Clone, Debug)]
pub(crate) struct PermissionTimelineEvent {
    pub request_id: String,
    pub tool_title: String,
    pub timestamp: String,
    pub outcome: Option<String>,
}

impl PermissionTimelineEvent {
    pub(crate) fn into_thinking_event(self) -> AgentThinkingEvent {
        let resolved = self.outcome.is_some();
        let mut data = serde_json::json!({
            "request_id": self.request_id,
            "status": if resolved { "resolved" } else { "pending" },
        });
        if let Some(label) = &self.outcome {
            data["outcome"] = serde_json::Value::String(label.clone());
        }
        AgentThinkingEvent {
            event_type: ThinkingEventType::ToolExecutionStart,
            timestamp: self.timestamp,
            title: format!("Asked: {}", self.tool_title),
            event_id: Some(format!("acp-permission-{}", self.request_id)),
            description: self.outcome,
            data: Some(data),
            duration_ms: None,
            has_full_text: false,
        }
    }
}

/// Map the agent's permission request onto the view shared with the UI.
pub(crate) fn permission_request_view(
    request_id: &str,
    request: &RequestPermissionRequest,
) -> PermissionRequestView {
    PermissionRequestView {
        request_id: request_id.to_string(),
        tool_call: permission_tool_call_view(request),
        options: request.options.iter().map(permission_option_view).collect(),
    }
}

/// The title used in the timeline's "Asked: <tool title>" event.
pub(crate) fn permission_tool_title(request: &RequestPermissionRequest) -> String {
    request
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "Tool call".to_string())
}

/// The label a chosen option gets in the timeline. Known ACP kinds have
/// fixed labels; an unknown future kind keeps the agent's own option name.
pub(crate) fn option_outcome_label(option: &PermissionOptionView) -> String {
    match option.kind.as_str() {
        "allow_once" => "Allowed once",
        "allow_always" => "Allowed always",
        "reject_once" => "Rejected",
        "reject_always" => "Rejected always",
        _ if !option.name.trim().is_empty() => option.name.as_str(),
        _ => "Selected",
    }
    .to_string()
}

fn permission_tool_call_view(request: &RequestPermissionRequest) -> PermissionToolCallView {
    let fields = &request.tool_call.fields;
    PermissionToolCallView {
        title: fields.title.clone(),
        kind: fields.kind.map(|kind| tool_kind_name(kind).to_string()),
        raw_input: fields.raw_input.clone(),
        content: fields
            .content
            .as_ref()
            .map(|items| items.iter().filter_map(permission_content).collect())
            .unwrap_or_default(),
    }
}

fn permission_option_view(option: &PermissionOption) -> PermissionOptionView {
    PermissionOptionView {
        option_id: option.option_id.0.to_string(),
        name: option.name.clone(),
        kind: permission_option_kind_name(option.kind),
    }
}

fn permission_option_kind_name(kind: PermissionOptionKind) -> String {
    match kind {
        PermissionOptionKind::AllowOnce => "allow_once".to_string(),
        PermissionOptionKind::AllowAlways => "allow_always".to_string(),
        PermissionOptionKind::RejectOnce => "reject_once".to_string(),
        PermissionOptionKind::RejectAlways => "reject_always".to_string(),
        // Non-exhaustive ACP enum: serialize an unknown future kind rather
        // than inventing one of the known kinds.
        _ => serde_json::to_value(kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string()),
    }
}

fn permission_content(content: &ToolCallContent) -> Option<PermissionContent> {
    match content {
        ToolCallContent::Content(block) => match &block.content {
            ContentBlock::Text(text) => Some(PermissionContent::Text {
                text: text.text.clone(),
            }),
            _ => None,
        },
        ToolCallContent::Diff(diff) => Some(PermissionContent::Diff {
            path: diff.path.display().to_string(),
            old_text: diff.old_text.clone(),
            new_text: diff.new_text.clone(),
        }),
        // Terminal and session references are display-only and need features
        // Kyomi does not advertise (§6.6); unknown future variants are ignored.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(kind: &str, name: &str) -> PermissionOptionView {
        PermissionOptionView {
            option_id: "id".to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
        }
    }

    #[test]
    fn known_option_kinds_get_the_design_outcome_labels() {
        assert_eq!(option_outcome_label(&option("allow_once", "Allow once")), "Allowed once");
        assert_eq!(option_outcome_label(&option("allow_always", "Always")), "Allowed always");
        assert_eq!(option_outcome_label(&option("reject_once", "Reject")), "Rejected");
        assert_eq!(option_outcome_label(&option("reject_always", "Never")), "Rejected always");
        assert_eq!(option_outcome_label(&option("future_kind", "Agent name")), "Agent name");
        assert_eq!(option_outcome_label(&option("future_kind", "  ")), "Selected");
    }

    #[test]
    fn permission_timeline_event_is_asked_then_updated_with_its_outcome() {
        let asked = PermissionTimelineEvent {
            request_id: "7".to_string(),
            tool_title: "Write notes".to_string(),
            timestamp: "2026-12-20T00:00:00Z".to_string(),
            outcome: None,
        }
        .into_thinking_event();
        assert_eq!(asked.event_id.as_deref(), Some("acp-permission-7"));
        assert_eq!(asked.title, "Asked: Write notes");
        assert_eq!(asked.description, None);
        assert_eq!(asked.data.as_ref().expect("data")["status"], "pending");

        let resolved = PermissionTimelineEvent {
            request_id: "7".to_string(),
            tool_title: "Write notes".to_string(),
            timestamp: "2026-12-20T00:00:00Z".to_string(),
            outcome: Some("Allowed once".to_string()),
        }
        .into_thinking_event();
        assert_eq!(resolved.event_id, asked.event_id);
        assert_eq!(resolved.title, "Asked: Write notes");
        assert_eq!(resolved.description.as_deref(), Some("Allowed once"));
        assert_eq!(resolved.data.as_ref().expect("data")["status"], "resolved");
        assert_eq!(
            resolved.data.as_ref().expect("data")["outcome"],
            "Allowed once"
        );
    }
}
