// SPDX-License-Identifier: AGPL-3.0-or-later
//! Kyomi's authorized encrypted persistence and interface projections for agent-runtime.
use crate::adapter::DurableRun;
use crate::thinking::{AgentThinkingEvent, AgentThinkingTracker, ThinkingEventType};
use agent_runtime::{
    AppendCommand, DomainOutcome, EventSink, ExecutionError, Payload, PublicPayload, SinkReceipt,
    TransportOutcome, UNKNOWN_GUIDANCE,
};
use kyomi_auth::conversation_events::{ConversationStore, EventStoreError};
use std::collections::HashMap;
use std::sync::Arc;

/// Parse the tool's raw JSON payload for the UI schema. Unknown outcomes carry
/// verify-before-retry guidance ahead of that payload; strip it first.
fn tool_output_json(outcome_text: &str) -> serde_json::Value {
    let raw = outcome_text
        .strip_prefix(UNKNOWN_GUIDANCE)
        .map(str::trim_start)
        .unwrap_or(outcome_text);
    // A tool that answers in plain text keeps its text.
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

pub(crate) struct RuntimeSink {
    pub db: kyomi_core::DbPool,
    pub key: Arc<[u8; 32]>,
    pub user: String,
    pub workspace: String,
    pub run: DurableRun,
    pub tracker: Option<Arc<tokio::sync::Mutex<AgentThinkingTracker>>>,
    pub tools: tokio::sync::Mutex<HashMap<String, (String, serde_json::Value)>>,
}
impl RuntimeSink {
    async fn progress(
        tools: &tokio::sync::Mutex<HashMap<String, (String, serde_json::Value)>>,
        command: &AppendCommand,
    ) -> Option<AgentThinkingEvent> {
        let Payload::Public(payload) = &command.payload else {
            return None;
        };
        let (event_type, title, description, data, full) = match payload {
            PublicPayload::Planning { text } => (
                ThinkingEventType::AgentThought,
                "Planning".to_string(),
                Some(text.preview.clone()),
                None,
                text.detail.is_some(),
            ),
            PublicPayload::ToolIntent {
                tool_call_id,
                name,
                arguments,
            } => {
                tools
                    .lock()
                    .await
                    .insert(tool_call_id.0.clone(), (name.clone(), arguments.clone()));
                return None;
            }
            PublicPayload::ToolStarted { tool_call_id } => {
                let (name, input) = tools
                    .lock()
                    .await
                    .get(tool_call_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| (String::new(), serde_json::json!({})));
                (
                    ThinkingEventType::ToolExecutionStart,
                    kyomi_types::tool_names::tool_label(&name, &input),
                    Some("Working on it...".into()),
                    Some(
                        serde_json::json!({"tool_name":name,"tool_call_id":tool_call_id,"status":"processing", "schema":crate::thinking::format_tool_schema(&name, &input, true)}),
                    ),
                    false,
                )
            }
            PublicPayload::ToolOutcome {
                tool_call_id,
                text,
                transport,
                domain,
            } => {
                let (name, input) = tools
                    .lock()
                    .await
                    .get(tool_call_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| (String::new(), serde_json::json!({})));
                // Completion is a standalone persisted event: keep the original
                // arguments alongside the result for tool renderers and replay.
                let mut schema = crate::thinking::format_tool_schema(&name, &input, true);
                let output = tool_output_json(command.detail.as_deref().unwrap_or(&text.preview));
                if let (Some(schema), Some(output)) = (
                    schema.as_object_mut(),
                    crate::thinking::format_tool_schema(&name, &output, false).as_object(),
                ) {
                    schema.extend(output.clone());
                }
                let success = *transport == TransportOutcome::Completed
                    && *domain == DomainOutcome::Succeeded;
                (
                    ThinkingEventType::ToolExecutionEnd,
                    format!(
                        "{} {}",
                        if success { "\u{2705}" } else { "\u{274c}" },
                        kyomi_types::tool_names::tool_label(&name, &input)
                    ),
                    Some(text.preview.clone()),
                    Some(
                        serde_json::json!({"tool_name":name,"tool_call_id":tool_call_id,"status":"completed","success":success,
                        "transport":transport,"domain":domain,"result":text.preview,
                        "schema":schema}),
                    ),
                    text.detail.is_some(),
                )
            }
            _ => return None,
        };
        Some(AgentThinkingEvent {
            event_type,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title,
            event_id: Some(command.event_id.0.clone()),
            description,
            data,
            duration_ms: None,
            has_full_text: full,
        })
    }
}
#[async_trait::async_trait]
impl EventSink for RuntimeSink {
    async fn tool_outcome(
        &self,
        context: &agent_runtime::ExecutionContext,
        id: &agent_runtime::ToolCallId,
    ) -> Result<Option<agent_runtime::ToolOutcome>, ExecutionError> {
        if context.conversation_id != self.run.conversation_id || context.run_id != self.run.run_id
        {
            return Err(ExecutionError::Persistence("runtime scope mismatch".into()));
        }
        ConversationStore::new(&self.db, &self.key, &self.user, &self.workspace)
            .tool_outcome(&context.conversation_id, &context.run_id, id)
            .await
            .map_err(|error| ExecutionError::Persistence(error.to_string()))
    }
    async fn commit(&self, command: &AppendCommand) -> Result<SinkReceipt, ExecutionError> {
        if command.conversation_id != self.run.conversation_id || command.run_id != self.run.run_id
        {
            return Err(ExecutionError::Persistence("runtime scope mismatch".into()));
        }
        let progress = Self::progress(&self.tools, command).await;
        let projection = progress
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| ExecutionError::Persistence(error.to_string()))?;
        let store = ConversationStore::new(&self.db, &self.key, &self.user, &self.workspace);
        let mut attempt = 0;
        let receipt = loop {
            match store
                .fenced_execution_event(command, &self.run.lease, projection.as_ref())
                .await
            {
                Ok(receipt) => break receipt,
                Err(error) => {
                    // Bounded backpressure only for unavailable storage. Authorization, fencing,
                    // policy and conflicting retries never become success or invoke a dependent tool.
                    let retryable = matches!(
                        &error,
                        EventStoreError::Database(
                            sqlx::Error::Io(_)
                                | sqlx::Error::PoolTimedOut
                                | sqlx::Error::PoolClosed
                        )
                    );
                    if !retryable || attempt >= 2 {
                        return Err(ExecutionError::Persistence(error.to_string()));
                    }
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50 * attempt)).await;
                }
            }
        };
        let notification_error = if !receipt.duplicate
            && let Some(tracker) = &self.tracker
        {
            let mut tracker = tracker.lock().await;
            if let Payload::Public(PublicPayload::Usage { usage, cost, .. }) = &command.payload {
                match (
                    u32::try_from(usage.input_tokens),
                    u32::try_from(usage.output_tokens),
                ) {
                    (Ok(input), Ok(output)) => tracker
                        .try_update_token_usage(input, output, *cost)
                        .await
                        .err(),
                    _ => Some("Committed token usage exceeds the interface range".into()),
                }
            } else if let Some(event) = progress {
                tracker
                    .committed_execution_event(event, command.detail.as_deref())
                    .await
                    .err()
            } else {
                None
            }
        } else {
            None
        };
        if let Some(error) = &notification_error {
            tracing::warn!(event_id = %receipt.event_id.as_str(), %error, "Event committed but not notified; database history retained");
        }
        Ok(SinkReceipt {
            receipt,
            notification_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::{Text, ToolCallId};
    use serde_json::json;

    fn command(payload: PublicPayload) -> AppendCommand {
        AppendCommand {
            version: 1,
            conversation_id: agent_runtime::ConversationId("conversation".into()),
            run_id: agent_runtime::RunId("run".into()),
            event_id: agent_runtime::EventId("event".into()),
            idempotency_key: agent_runtime::IdempotencyKey("key".into()),
            payload: Payload::Public(payload),
            detail: None,
        }
    }

    #[test]
    fn unknown_guidance_does_not_hide_the_raw_tool_payload_from_schema_parsing() {
        let raw = r#"{"error":"timeout","datasource":"pg"}"#;
        let guided = format!("{UNKNOWN_GUIDANCE}\n\n{raw}");
        assert_eq!(
            tool_output_json(&guided),
            json!({"error": "timeout", "datasource": "pg"})
        );
        assert_eq!(
            tool_output_json(raw),
            json!({"error": "timeout", "datasource": "pg"})
        );
    }

    #[tokio::test]
    async fn completed_validation_retains_input_and_output_by_call_id() {
        let tools = tokio::sync::Mutex::new(HashMap::new());
        for (id, block) in [("first", "first chart"), ("second", "second chart")] {
            let intent = command(PublicPayload::ToolIntent {
                tool_call_id: ToolCallId(id.into()),
                name: "validate_chartml".into(),
                arguments: json!({"blocks": [block]}),
            });
            assert!(RuntimeSink::progress(&tools, &intent).await.is_none());
        }
        for (id, block) in [("second", "second chart"), ("first", "first chart")] {
            let mut outcome = command(PublicPayload::ToolOutcome {
                tool_call_id: ToolCallId(id.into()),
                text: Text {
                    preview: "Validation completed".into(),
                    detail: Some(agent_runtime::DetailId("detail".into())),
                },
                transport: TransportOutcome::Completed,
                domain: DomainOutcome::Succeeded,
            });
            outcome.detail = Some(json!({"valid": true, "blocks_checked": 1}).to_string());
            if id == "first" {
                outcome.detail = None;
                if let Payload::Public(PublicPayload::ToolOutcome { text, .. }) =
                    &mut outcome.payload
                {
                    text.preview = json!({"valid": true, "blocks_checked": 1}).to_string();
                    text.detail = None;
                }
            }
            let event = RuntimeSink::progress(&tools, &outcome).await.unwrap();
            assert_eq!(event.event_type, ThinkingEventType::ToolExecutionEnd);
            assert_eq!(
                event.data.unwrap()["schema"],
                json!({
                    "tool": "validate_chartml",
                    "input": {"blocks": [block]},
                    "output": {"valid": true, "blocks_checked": 1},
                })
            );
        }
    }
}
