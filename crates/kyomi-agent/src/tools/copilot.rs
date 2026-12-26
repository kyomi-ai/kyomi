// SPDX-License-Identifier: AGPL-3.0-or-later

//! Copilot tools — push chart and watch-draft updates via WebSocket.
//!
//! These tools are used by the chart and watch copilots to send real-time
//! content updates to the frontend. They are only available in copilot mode
//! (`is_copilot_only() -> true`).
//!
//! The dashboard copilot's equivalent, `UpdateDashboardCopilotTool`, was
//! deleted in KYO-536 — it had no document identity and could only push a
//! WebSocket draft the user then saved by hand. The dashboard and knowledge
//! copilots now write directly through the real, DB-mutating document tools
//! (`crate::tools::dashboard::ModifyDashboardTool`,
//! `crate::tools::document::DocumentEditTool`,
//! `crate::tools::knowledge::WriteDocumentTool`), scoped to the open
//! document via `ToolContext::document_id`.

use kyomi_types::watch_query;
use async_trait::async_trait;
use kyomi_core::{MessageType, WebSocketMessage};

use crate::tools::{AgentTool, ToolContext};
use crate::types::ToolAnnotations;

// ---------------------------------------------------------------------------
// Shared validation-failure result
// ---------------------------------------------------------------------------

/// Build the structured tool result for a copilot input-validation failure.
///
/// Uses [`kyomi_core::Error::user_message`] rather than `Display` so the
/// variant tag (`bad request: `) never reaches the retry guidance shown to
/// the model or the text rendered to the user (KYO-389, same species as
/// KYO-380's `watch_execution_error_message`).
///
/// No `tracing` call here deliberately: unlike KYO-380, these are user-input
/// validation failures (the model supplied bad ChartML / a bad cron
/// expression / a bad mode), not system faults. They're already surfaced to
/// both the model and the user via this result, and the model retries.
/// Logging every rejected model draft would be noise, not signal.
fn validation_failure_result(headline: &str, e: &kyomi_core::Error) -> String {
    let error_message = e.user_message();
    serde_json::json!({
        "success": false,
        "validation_failed": true,
        "error_count": 1,
        "errors": [error_message],
        "message": format!("{headline}\n{error_message}"),
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// UpdateChartCopilotTool
// ---------------------------------------------------------------------------

/// Push chart content updates to the frontend via WebSocket.
///
/// Validates ChartML content before sending. If validation fails, returns
/// errors so the LLM can fix and retry.
pub struct UpdateChartCopilotTool;

#[async_trait]
impl AgentTool for UpdateChartCopilotTool {
    fn name(&self) -> &str {
        "update_chart"
    }

    fn description(&self) -> &str {
        "Update the chart configuration. Use this to apply changes to the \
         chart the user is editing. You MUST provide the COMPLETE updated \
         ChartML YAML and a brief summary of changes. ChartML is validated \
         before sending — fix any errors and retry."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "The complete updated ChartML YAML content"
                },
                "summary": {
                    "type": "string",
                    "description": "Brief explanation of what was changed"
                }
            },
            "required": ["content", "summary"]
        })
    }

    fn is_copilot_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(false),
            ..Default::default()
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> kyomi_core::Result<String> {
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest(
                    "Missing required parameter 'content'".into(),
                )
            })?;
        let summary = args
            .get("summary")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest(
                    "Missing required parameter 'summary'".into(),
                )
            })?;

        // Validate ChartML content — wrap in a fenced block for the validator
        let fenced = format!("```chartml\n{content}\n```");
        if let Err(e) = kyomi_auth::chartml_validation::validate_content(&fenced, Some(&ctx.query_context())).await {
            return Ok(validation_failure_result(
                "ChartML validation failed. Fix these issues and try again:",
                &e,
            ));
        }
        kyomi_auth::chartml_validation::check_mcp_connections(&ctx.db, &ctx.workspace_id, &fenced)
            .await?;

        let mut msg = WebSocketMessage::new(MessageType::ChartUpdate)
            .with_data(serde_json::json!({
                "content": content,
                "summary": summary,
                "context_type": "chart_builder_copilot",
            }));

        if let Some(ref sid) = ctx.session_id {
            msg = msg.with_session(sid);
        }

        ctx.ws_manager.for_workspace(&ctx.workspace_id).send_to_user(&ctx.user_id, msg).await;

        Ok(serde_json::json!({
            "success": true,
            "message": "Chart content sent to user",
        })
        .to_string())
    }
}

// ---------------------------------------------------------------------------
// UpdateWatchCopilotTool
// ---------------------------------------------------------------------------

/// Push watch configuration drafts to the frontend via WebSocket.
///
/// Mirrors [`UpdateChartCopilotTool`] for the watch copilot: the agent calls
/// this tool with the fields it wants to change and the backend validates the
/// cron expression and mode, then broadcasts a [`MessageType::WatchUpdate`]
/// message that the watch form auto-applies as a draft. The user saves the
/// watch themselves — this tool does NOT persist to the database.
///
/// Distinct from the real `update_watch` tool ([`crate::tools::watch::UpdateWatchTool`]),
/// which writes directly to Postgres and is the one MCP and chat agents use.
pub struct UpdateWatchCopilotTool;

#[async_trait]
impl AgentTool for UpdateWatchCopilotTool {
    fn name(&self) -> &str {
        "update_watch_draft"
    }

    fn description(&self) -> &str {
        "Draft an update to the watch the user is editing in the modal. \
         Provide only the fields you want to change, plus a brief summary. \
         This tool pushes the draft into the user's open watch form — it \
         does NOT save the watch to the database. The user will click Save \
         in the modal when they're ready. The cron schedule is validated \
         before sending — fix any errors and retry."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Short, descriptive watch name"
                },
                "prompt": {
                    "type": "string",
                    "description": "Monitoring instruction for the watch agent"
                },
                "timezone": {
                    "type": "string",
                    "description": "IANA schedule timezone (e.g. Australia/Sydney). Omission preserves the current zone; use UTC to explicitly switch to UTC."
                },
                "schedule": {
                    "type": "string",
                    "description": "Wall-clock cron in the saved schedule timezone (5 fields: minute hour day-of-month month day-of-week). Preserve the named zone when editing."
                },
                "mode": {
                    "type": "string",
                    "enum": ["alert", "report"],
                    "description": "'alert' = conditional monitoring, 'report' = scheduled summary every run"
                },
                "slack_channel_id": {
                    "type": "string",
                    "description": "Optional Slack channel ID for delivery"
                },
                "alert_emails": {
                    "type": "string",
                    "description": "Comma-separated list of email addresses for alerts"
                },
                "alert_emails_enabled": {
                    "type": "boolean",
                    "description": "Whether email alerts are enabled"
                },
                "queries": {
                    "type": "array",
                    "items": watch_query::item_schema(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "comment": {
                                "type": "string",
                                "description": "Why this query matters for the watch"
                            },
                            "sql": {
                                "type": "string",
                                "description": "SQL query text"
                            },
                            "datasource": {
                                "type": "string",
                                "description": "Datasource slug the query targets"
                            }
                        },
                        "required": ["comment", "sql", "datasource"]
                    })),
                    "description": "Reference queries the monitoring agent can use: SQL queries or MCP tool calls"
                },
                "summary": {
                    "type": "string",
                    "description": "Brief explanation of what was changed"
                }
            },
            "required": ["summary"]
        })
    }

    fn is_copilot_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(false),
            ..Default::default()
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> kyomi_core::Result<String> {
        let summary = args
            .get("summary")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest(
                    "Missing required parameter 'summary'".into(),
                )
            })?;

        // Validate cron expression if provided. Mirrors the ChartML validator
        // pattern in UpdateChartCopilotTool: on failure, return a structured
        // error result so the LLM can correct and retry rather than erroring
        // out the turn.
        if let Some(schedule) = args.get("schedule").and_then(|v| v.as_str())
            && let Err(e) = kyomi_auth::watch_service::parse_schedule(schedule)
        {
            return Ok(validation_failure_result(
                "Watch schedule validation failed. Fix the cron expression and try again:",
                &e,
            ));
        }

        if let Some(timezone) = args.get("timezone").and_then(|v| v.as_str())
            && let Err(error) = kyomi_auth::watch_service::parse_timezone(Some(timezone))
        {
            return Ok(validation_failure_result("Watch timezone validation failed:", &error));
        }

        // Validate mode if provided.
        if let Some(mode) = args.get("mode").and_then(|v| v.as_str())
            && let Err(e) = kyomi_auth::watch_service::validate_watch_mode(mode)
        {
            return Ok(validation_failure_result(
                "Watch mode validation failed. Fix the mode and try again:",
                &e,
            ));
        }

        if let Some(queries) = args.get("queries")
            && let Err(message) = watch_query::check_queries(queries)
        {
            return Ok(validation_failure_result(
                "Watch queries validation failed:",
                &kyomi_core::Error::BadRequest(message),
            ));
        }

        // Build the data payload with every provided field. Summary and
        // context_type are always present; everything else is optional and
        // only forwarded when supplied so the frontend can merge partial
        // updates cleanly.
        let mut data = serde_json::Map::new();
        for field in [
            "name",
            "prompt",
            "schedule",
            "timezone",
            "mode",
            "slack_channel_id",
            "alert_emails",
            "alert_emails_enabled",
            "queries",
        ] {
            if let Some(v) = args.get(field) {
                data.insert(field.to_string(), v.clone());
            }
        }
        data.insert("summary".to_string(), serde_json::Value::String(summary.to_string()));
        data.insert(
            "context_type".to_string(),
            serde_json::Value::String("watch_copilot".to_string()),
        );

        let mut msg = WebSocketMessage::new(MessageType::WatchUpdate)
            .with_data(serde_json::Value::Object(data));

        if let Some(ref sid) = ctx.session_id {
            msg = msg.with_session(sid);
        }

        ctx.ws_manager.for_workspace(&ctx.workspace_id).send_to_user(&ctx.user_id, msg).await;

        Ok(serde_json::json!({
            "success": true,
            "message": "Watch configuration sent to user",
        })
        .to_string())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_auth::websocket::WebSocketManager;

    use crate::test_support::{build_ctx, seed_user_and_workspace, test_pool};

    // -- UpdateChartCopilotTool ----------------------------------------------

    #[test]
    fn update_chart_copilot_name() {
        assert_eq!(UpdateChartCopilotTool.name(), "update_chart");
    }

    #[test]
    fn update_chart_copilot_description_not_empty() {
        assert!(!UpdateChartCopilotTool.description().is_empty());
    }

    #[test]
    fn update_chart_copilot_is_copilot_only() {
        assert!(UpdateChartCopilotTool.is_copilot_only());
    }

    #[test]
    fn update_chart_copilot_schema_requires_content_and_summary() {
        let schema = UpdateChartCopilotTool.parameters_schema();
        let required = schema["required"].as_array().expect("required is array");
        assert!(required.contains(&serde_json::json!("content")));
        assert!(required.contains(&serde_json::json!("summary")));
        assert_eq!(required.len(), 2);
    }

    #[test]
    fn update_chart_copilot_annotations_not_read_only() {
        let ann = UpdateChartCopilotTool
            .annotations()
            .expect("has annotations");
        assert_eq!(ann.read_only_hint, Some(false));
        assert!(ann.destructive_hint.is_none());
    }

    // -- UpdateWatchCopilotTool ----------------------------------------------

    #[test]
    fn update_watch_copilot_name() {
        assert_eq!(UpdateWatchCopilotTool.name(), "update_watch_draft");
    }

    #[test]
    fn update_watch_copilot_description_not_empty() {
        assert!(!UpdateWatchCopilotTool.description().is_empty());
    }

    #[test]
    fn update_watch_copilot_is_copilot_only() {
        assert!(UpdateWatchCopilotTool.is_copilot_only());
    }

    #[test]
    fn update_watch_copilot_schema_requires_summary() {
        let schema = UpdateWatchCopilotTool.parameters_schema();
        let required = schema["required"].as_array().expect("required is array");
        assert!(required.contains(&serde_json::json!("summary")));
        assert_eq!(required.len(), 1);
    }

    #[test]
    fn update_watch_copilot_schema_has_expected_optional_fields() {
        let schema = UpdateWatchCopilotTool.parameters_schema();
        let props = schema["properties"].as_object().expect("properties");
        for field in [
            "name",
            "prompt",
            "schedule",
            "timezone",
            "mode",
            "slack_channel_id",
            "alert_emails",
            "alert_emails_enabled",
            "queries",
            "summary",
        ] {
            assert!(
                props.contains_key(field),
                "schema missing property '{field}'"
            );
        }
    }

    #[test]
    fn update_watch_copilot_annotations_not_read_only() {
        let ann = UpdateWatchCopilotTool
            .annotations()
            .expect("has annotations");
        assert_eq!(ann.read_only_hint, Some(false));
        assert!(ann.destructive_hint.is_none());
    }

    // -- validation_failure_result (KYO-389) ---------------------------------
    //
    // The three copilot tool paths above all fail validation through
    // `kyomi_core::Error::BadRequest`, whose `Display` is `"bad request: {0}"`.
    // These tests drive `validation_failure_result` — the exact function each
    // of the three sites calls, with the exact headline literal each site
    // uses — through a real `BadRequest` and confirm the variant tag never
    // reaches either the `errors` array or the `message` field the model and
    // user see.

    #[test]
    fn validation_failure_result_chartml_strips_tag_and_keeps_detail() {
        let e = kyomi_core::Error::BadRequest(
            "line 4: unknown chart type 'foo-bar'".to_string(),
        );
        let result = validation_failure_result(
            "ChartML validation failed. Fix these issues and try again:",
            &e,
        );
        let json: serde_json::Value = serde_json::from_str(&result).expect("valid json");

        assert_eq!(
            json["errors"][0].as_str().unwrap(),
            "line 4: unknown chart type 'foo-bar'"
        );
        assert_eq!(
            json["message"].as_str().unwrap(),
            "ChartML validation failed. Fix these issues and try again:\n\
             line 4: unknown chart type 'foo-bar'"
        );
    }

    #[test]
    fn validation_failure_result_watch_schedule_strips_tag_and_keeps_detail() {
        let e = kyomi_core::Error::BadRequest(
            "cron expression must have 5 fields, got 3".to_string(),
        );
        let result = validation_failure_result(
            "Watch schedule validation failed. Fix the cron expression and try again:",
            &e,
        );
        let json: serde_json::Value = serde_json::from_str(&result).expect("valid json");

        assert_eq!(
            json["errors"][0].as_str().unwrap(),
            "cron expression must have 5 fields, got 3"
        );
        assert_eq!(
            json["message"].as_str().unwrap(),
            "Watch schedule validation failed. Fix the cron expression and try again:\n\
             cron expression must have 5 fields, got 3"
        );
    }

    #[test]
    fn validation_failure_result_watch_mode_strips_tag_and_keeps_detail() {
        let e = kyomi_core::Error::BadRequest(
            "mode must be 'alert' or 'report', got 'summary'".to_string(),
        );
        let result = validation_failure_result(
            "Watch mode validation failed. Fix the mode and try again:",
            &e,
        );
        let json: serde_json::Value = serde_json::from_str(&result).expect("valid json");

        assert_eq!(
            json["errors"][0].as_str().unwrap(),
            "mode must be 'alert' or 'report', got 'summary'"
        );
        assert_eq!(
            json["message"].as_str().unwrap(),
            "Watch mode validation failed. Fix the mode and try again:\n\
             mode must be 'alert' or 'report', got 'summary'"
        );
    }

    // =========================================================================
    // KYO-537 characterization tests — execute() behavior.
    // =========================================================================
    //
    // The `UpdateDashboardCopilotTool` pins that used to live here
    // (`update_dashboard_copilot_missing_content_is_bad_request`,
    // `update_dashboard_copilot_missing_summary_is_bad_request`, and —
    // named explicitly by KYO-537 as the one pin this ticket was expected
    // to flip — `update_dashboard_copilot_writes_nothing_to_db_only_sends_websocket`)
    // are gone along with the tool itself (KYO-536). The dashboard copilot
    // now writes through the real `modify_dashboard` tool; its "persists to
    // the DB and creates a version row" and "refuses to write outside its
    // scoped document" replacements live in `tools/dashboard.rs` next to
    // `ModifyDashboardTool`'s other characterization tests
    // (`modify_dashboard_copilot_scoped_write_persists_and_versions` and
    // `modify_dashboard_copilot_scope_refuses_other_document`). The
    // equivalent for the knowledge copilot's targeted edit lives in
    // `tools/document/edit.rs`.

    // -- UpdateChartCopilotTool ------------------------------------------------

    #[tokio::test]
    async fn update_chart_copilot_missing_content_is_bad_request() {
        let ctx = build_ctx(test_pool().await);
        let err = UpdateChartCopilotTool
            .execute(serde_json::json!({"summary": "a change"}), &ctx)
            .await
            .expect_err("content is required");
        assert!(matches!(err, kyomi_core::Error::BadRequest(_)), "got: {err:?}");
    }

    #[tokio::test]
    async fn update_chart_copilot_missing_summary_is_bad_request() {
        let ctx = build_ctx(test_pool().await);
        let err = UpdateChartCopilotTool
            .execute(serde_json::json!({"content": "data: {}"}), &ctx)
            .await
            .expect_err("summary is required");
        assert!(matches!(err, kyomi_core::Error::BadRequest(_)), "got: {err:?}");
    }

    #[tokio::test]
    async fn update_chart_copilot_invalid_chartml_returns_validation_failure() {
        let ctx = build_ctx(test_pool().await);
        // Missing the required 'visualize' key.
        let result = UpdateChartCopilotTool
            .execute(
                serde_json::json!({"content": "type: chart\nversion: 1\ndata: {provider: inline, rows: [{x: 1}]}", "summary": "try a chart"}),
                &ctx,
            )
            .await
            .expect("a validation failure is a structured result, not an Err");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("json");

        assert_eq!(parsed["success"], serde_json::json!(false), "{result}");
        assert_eq!(parsed["validation_failed"], serde_json::json!(true), "{result}");
        assert!(parsed["errors"][0].as_str().unwrap().contains("schema"), "{result}");
        assert!(parsed["errors"][0].as_str().unwrap().contains("visualize"), "{result}");
    }

    #[tokio::test]
    async fn update_chart_copilot_chartml_sql_requires_authorized_dry_run() {
        let ctx = build_ctx(test_pool().await);
        let result = UpdateChartCopilotTool.execute(serde_json::json!({
            "content": "type: chart\nversion: 1\ndata: {datasource: absent, query: SELECT 1}\nvisualize: {type: bar}",
            "summary": "SQL chart"
        }), &ctx).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["success"], false, "{result}");
        assert!(parsed["errors"][0].as_str().unwrap().contains("sql_datasource"), "{result}");
    }

    #[tokio::test]
    async fn update_chart_copilot_happy_path_sends_websocket() {
        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        let manager = WebSocketManager::new(None, db.clone());
        let (_conn, mut rx) = manager.connect("user-a").expect("connect user-a");
        rx.try_recv().expect("heartbeat");

        let mut ctx = build_ctx(db);
        ctx.ws_manager = manager;

        let content = "type: chart\nversion: 1\ndata: {provider: inline, rows: [{x: 1}]}\nvisualize: {type: bar}";
        let result = UpdateChartCopilotTool
            .execute(
                serde_json::json!({"content": content, "summary": "Switched to a bar chart"}),
                &ctx,
            )
            .await
            .expect("execute");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("json");

        assert_eq!(
            parsed,
            serde_json::json!({"success": true, "message": "Chart content sent to user"}),
            "{result}"
        );

        let msg = rx.try_recv().expect("chart_update broadcast");
        assert!(msg.contains("\"type\":\"chart_update\""), "{msg}");
        assert!(msg.contains("\"context_type\":\"chart_builder_copilot\""), "{msg}");
    }

    // -- UpdateWatchCopilotTool ------------------------------------------------

    #[tokio::test]
    async fn update_watch_copilot_missing_summary_is_bad_request() {
        let ctx = build_ctx(test_pool().await);
        let err = UpdateWatchCopilotTool
            .execute(serde_json::json!({"name": "My Watch"}), &ctx)
            .await
            .expect_err("summary is required");
        assert!(matches!(err, kyomi_core::Error::BadRequest(_)), "got: {err:?}");
    }

    #[tokio::test]
    async fn update_watch_copilot_invalid_schedule_returns_validation_failure() {
        let ctx = build_ctx(test_pool().await);
        let result = UpdateWatchCopilotTool
            .execute(
                serde_json::json!({"schedule": "0 9 * *", "summary": "daily check"}),
                &ctx,
            )
            .await
            .expect("a validation failure is a structured result, not an Err");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("json");

        assert_eq!(parsed["success"], serde_json::json!(false), "{result}");
        assert_eq!(parsed["validation_failed"], serde_json::json!(true), "{result}");
        assert!(
            parsed["errors"][0].as_str().unwrap_or_default().contains("Invalid cron expression"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn timezone_watch_copilot_invalid_zone_returns_validation_failure() {
        let ctx = build_ctx(test_pool().await);
        let result = UpdateWatchCopilotTool.execute(serde_json::json!({"timezone": "+11:00", "summary": "Set local schedule"}), &ctx).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["success"], false);
        assert_eq!(parsed["validation_failed"], true);
        assert!(parsed["errors"][0].as_str().unwrap().contains("IANA"));
    }

    #[tokio::test]
    async fn update_watch_copilot_invalid_mode_returns_validation_failure() {
        let ctx = build_ctx(test_pool().await);
        let result = UpdateWatchCopilotTool
            .execute(
                serde_json::json!({"mode": "summary", "summary": "daily check"}),
                &ctx,
            )
            .await
            .expect("a validation failure is a structured result, not an Err");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("json");

        assert_eq!(parsed["success"], serde_json::json!(false), "{result}");
        assert_eq!(
            parsed["errors"][0],
            serde_json::json!("Watch mode must be 'alert' or 'report'"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn update_watch_copilot_happy_path_forwards_only_provided_fields() {
        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        let manager = WebSocketManager::new(None, db.clone());
        let (_conn, mut rx) = manager.connect("user-a").expect("connect user-a");
        rx.try_recv().expect("heartbeat");

        let mut ctx = build_ctx(db);
        ctx.ws_manager = manager;

        let result = UpdateWatchCopilotTool
            .execute(
                serde_json::json!({
                    "name": "Revenue Watch",
                    "schedule": "0 9 * * *",
                    "timezone": "Australia/Sydney",
                    "summary": "Drafted a daily revenue watch",
                }),
                &ctx,
            )
            .await
            .expect("execute");
        let parsed: serde_json::Value = serde_json::from_str(&result).expect("json");

        assert_eq!(
            parsed,
            serde_json::json!({"success": true, "message": "Watch configuration sent to user"}),
            "{result}"
        );

        let msg = rx.try_recv().expect("watch_update broadcast");
        let msg_json: serde_json::Value = serde_json::from_str(&msg).expect("valid json");
        assert_eq!(msg_json["type"], serde_json::json!("watch_update"), "{msg}");
        assert_eq!(msg_json["data"]["name"], serde_json::json!("Revenue Watch"), "{msg}");
        assert_eq!(msg_json["data"]["timezone"], "Australia/Sydney", "{msg}");
        assert_eq!(msg_json["data"]["schedule"], serde_json::json!("0 9 * * *"), "{msg}");
        assert_eq!(
            msg_json["data"]["context_type"],
            serde_json::json!("watch_copilot"),
            "{msg}"
        );
        // Fields the caller never supplied (prompt, mode, slack_channel_id, ...)
        // must be absent, not present-as-null — the frontend merges partial
        // updates and a stray null would clobber existing draft state.
        assert!(msg_json["data"].get("prompt").is_none(), "{msg}");
        assert!(msg_json["data"].get("mode").is_none(), "{msg}");
    }
}
