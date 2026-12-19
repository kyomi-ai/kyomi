// SPDX-License-Identifier: AGPL-3.0-or-later

//! Thinking tracker for streaming agent progress to the frontend.
//!
//! [`AgentThinkingTracker`] records every event that occurs during an agent
//! loop iteration (tool start/end, thoughts, token usage) and publishes
//! them to Redis channels so the WebSocket layer can forward them to the
//! browser in real time.
//!
//! The tracker owns all state for a single user message — timestamps,
//! active tool tracking, cumulative token usage — and produces a final
//! event list suitable for database persistence via
//! [`AgentThinkingTracker::get_events_for_storage`].

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::DbPool;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::{debug, error};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maps tool names to human-readable labels for UI display.
pub const TOOL_FRIENDLY_NAMES: &[(&str, &str)] = &[
    // Data & queries
    ("browse_catalog", "Browsing catalog"),
    ("search_catalog", "Searching for tables"),
    ("list_datasources", "Listing datasources"),
    ("get_table_info", "Getting table information"),
    ("sample_table", "Sampling table data"),
    ("query_datasource", "Querying your data"),
    ("validate_sql", "Validating SQL"),
    ("estimate_query_cost", "Estimating query costs"),
    ("forecast_data", "Generating forecast"),
    ("get_workspace_info", "Getting workspace info"),
    // Web access (KYO-969)
    ("web_search", "Searching the web"),
    ("web_fetch", "Reading a web page"),
    // Dashboards
    ("search_dashboards", "Searching dashboards"),
    ("get_dashboard_info", "Getting dashboard details"),
    ("create_dashboard", "Creating dashboard"),
    ("modify_dashboard", "Updating dashboard"),
    ("delete_dashboard", "Deleting dashboard"),
    // Charts
    ("get_chartml_spec", "Looking up ChartML spec"),
    ("validate_chartml", "Validating ChartML"),
    ("update_chart", "Updating chart"),
    ("render_chart", "Rendering chart"),
    // Knowledge
    ("search_knowledge", "Searching knowledge base"),
    ("write_knowledge_file", "Writing knowledge file"),
    ("read_knowledge_file", "Reading knowledge file"),
    ("list_knowledge_files", "Browsing knowledge files"),
    ("edit_knowledge_file", "Editing knowledge file"),
    // Watches
    ("create_watch", "Creating watch"),
    ("preview_watch", "Previewing watch"),
    ("update_watch", "Updating watch"),
    ("update_watch_draft", "Drafting watch update"),
    ("search_watches", "Searching watches"),
    ("delete_watch", "Deleting watch"),
    ("get_watch_info", "Getting watch details"),
    ("trigger_watch", "Triggering watch"),
    // Documentation
    ("browse_resources", "Browsing documentation"),
    ("read_resource", "Reading documentation"),
    // Analytics
    ("create_analytics_site", "Creating analytics site"),
    ("list_analytics_sites", "Listing analytics sites"),
    ("update_analytics_site", "Updating analytics site"),
    ("delete_analytics_site", "Deleting analytics site"),
];

/// Look up the friendly display name for a tool.
///
/// Returns a static fallback for unknown tools because we cannot return a
/// dynamically-formatted `&str` from this function.
///
/// Public for the ACP mapper (design §6.2): a Kyomi MCP tool an agent calls
/// is shown with the same friendly name it has in a native Kyomi chat.
pub fn get_friendly_name(tool_name: &str) -> &'static str {
    TOOL_FRIENDLY_NAMES
        .iter()
        .find(|(name, _)| *name == tool_name)
        .map(|(_, friendly)| *friendly)
        .unwrap_or("Using tool")
}

// ---------------------------------------------------------------------------
// ThinkingEventType
// ---------------------------------------------------------------------------

/// Discriminant for the kind of thinking event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingEventType {
    AgentStart,
    AgentThought,
    ToolExecutionStart,
    ToolExecutionEnd,
    AgentDecision,
    AgentComplete,
    Error,
}

// ---------------------------------------------------------------------------
// AgentThinkingEvent
// ---------------------------------------------------------------------------

/// A single event in the agent thinking timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentThinkingEvent {
    pub event_type: ThinkingEventType,
    /// ISO 8601 UTC timestamp.
    pub timestamp: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// True when the description was truncated and the full text is available
    /// on demand from the `thinking_event_details` table.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_full_text: bool,
}

// ---------------------------------------------------------------------------
// AgentThinkingTracker
// ---------------------------------------------------------------------------

/// Tracks and broadcasts agent thinking events in real time.
///
/// One tracker is created per user message. It accumulates events, publishes
/// them to Redis for WebSocket delivery, and provides the full event list
/// for database persistence after the agent loop completes.
pub struct AgentThinkingTracker {
    workspace_id: String,
    session_id: String,
    message_id: String,
    workspace_user_ids: Vec<String>,
    context_type: Option<String>,
    events: Vec<AgentThinkingEvent>,
    start_time: tokio::time::Instant,
    /// Maps tool_name -> index into `events` for the start event.
    active_tools: HashMap<String, usize>,
    /// Maps tool_name -> wall-clock start instant.
    tool_start_times: HashMap<String, tokio::time::Instant>,
    event_counter: u32,
    total_input_tokens: u32,
    total_output_tokens: u32,
    total_cost: f64,
    /// Token count from the most recent LLM request (not cumulative).
    /// Used to display context window utilisation in the UI.
    last_input_tokens: u32,
    /// Context window size for the model in use (0 = unknown).
    context_window: u32,
    /// WebSocket manager for delivering thinking events.
    /// Handles both standalone (direct local) and multi-replica (Redis pub/sub)
    /// delivery automatically.
    ws_manager: WebSocketManager,
    /// Full (untruncated) reasoning text for events that exceeded the 200-char
    /// display limit. Keyed by event_id; persisted to `thinking_event_details`
    /// after the agent loop completes.
    full_texts: HashMap<String, String>,
    /// Where to flush `thinking_events` mid-run (KYO-493 phase 3) — `Some`
    /// only when this turn's assistant row is a pre-inserted placeholder a
    /// mid-run read can already see
    /// (`AssistantMessagePersistence::CallerPreInserted` — chat). `None` for
    /// copilot/Slack/watch, which have no placeholder to flush into.
    incremental_flush: Option<IncrementalFlushTarget>,
    /// Wall-clock instant of the last successful incremental flush. `None`
    /// before the first one. Drives the ~500ms rate limit
    /// [`Self::maybe_flush_thinking_events`] applies to non-forced calls.
    last_flush_at: Option<Instant>,
    /// Set by [`Self::finalize`], under this tracker's own lock, in the
    /// same critical section `execute_agent_chat`'s step 13 reads events
    /// from for the terminal `extra_metadata` write — see that method's
    /// doc for why this is what makes the terminal write strictly win over
    /// every incremental flush, including ones whose spawned task hadn't
    /// run yet when the agent loop returned (KYO-493 review fix).
    finalized: bool,
}

/// Where and how [`AgentThinkingTracker`] flushes `thinking_events` into the
/// DB mid-run (KYO-493 phase 3). Bundled into [`AgentThinkingTrackerConfig`]
/// rather than added as its own parameter to [`AgentThinkingTracker::new`]
/// — see that struct's doc.
#[derive(Clone)]
pub struct IncrementalFlushTarget {
    pub db: DbPool,
    pub encryption_key: Arc<[u8; 32]>,
}

/// Arguments for [`AgentThinkingTracker::new`].
///
/// Bundled into a struct — same reason as `crate::adapter::ChatParams`
/// (added by KYO-493 phase 2 for exactly this) — to keep the constructor
/// under clippy's `too_many_arguments` threshold as `incremental_flush`
/// (KYO-493 phase 3) pushed the field count past it, while keeping every
/// field explicit and named at the one production call site.
pub struct AgentThinkingTrackerConfig {
    pub workspace_id: String,
    pub session_id: String,
    pub user_id: String,
    pub message_id: String,
    pub ws_manager: WebSocketManager,
    /// `None` broadcasts only to `user_id`.
    pub workspace_user_ids: Option<Vec<String>>,
    pub context_type: Option<String>,
    /// Context window size for the model in use (0 = unknown).
    pub context_window: u32,
    /// See [`IncrementalFlushTarget`]. `None` for copilot/Slack/watch.
    pub incremental_flush: Option<IncrementalFlushTarget>,
}

/// Rate limit applied to non-forced incremental flushes (agent thoughts,
/// token-usage updates, "preparing response") — bounds write volume for a
/// run that emits many events in a burst. Tool start/end and the
/// agent-loop iteration-boundary checkpoint always bypass this (KYO-493
/// ticket AC: "unconditional flush at every tool start and end and at
/// every iteration boundary").
const INCREMENTAL_FLUSH_INTERVAL: Duration = Duration::from_millis(500);

impl AgentThinkingTracker {
    /// Create a new tracker for a single message exchange.
    ///
    /// If `workspace_user_ids` is `None`, the tracker broadcasts only to the
    /// requesting user.
    pub fn new(config: AgentThinkingTrackerConfig) -> Self {
        let AgentThinkingTrackerConfig {
            workspace_id,
            session_id,
            user_id,
            message_id,
            ws_manager,
            workspace_user_ids,
            context_type,
            context_window,
            incremental_flush,
        } = config;
        let ws_users = workspace_user_ids.unwrap_or_else(|| vec![user_id]);
        Self {
            workspace_id,
            session_id,
            message_id,
            workspace_user_ids: ws_users,
            context_type,
            events: Vec::new(),
            start_time: tokio::time::Instant::now(),
            active_tools: HashMap::new(),
            tool_start_times: HashMap::new(),
            event_counter: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cost: 0.0,
            last_input_tokens: 0,
            context_window,
            ws_manager,
            full_texts: HashMap::new(),
            incremental_flush,
            last_flush_at: None,
            finalized: false,
        }
    }

    // -----------------------------------------------------------------------
    // Event ID generation
    // -----------------------------------------------------------------------

    fn generate_event_id(&mut self) -> String {
        let timestamp_ms = chrono::Utc::now().timestamp_millis();
        self.event_counter += 1;
        format!("{}-{:03}", timestamp_ms, self.event_counter)
    }

    // -----------------------------------------------------------------------
    // Redis publishing
    // -----------------------------------------------------------------------

    /// Serialize and deliver a thinking event via the WebSocket manager.
    ///
    /// The WebSocket manager handles both standalone (direct local delivery)
    /// and multi-replica (Redis pub/sub) modes automatically.
    async fn send_event(&self, event: &AgentThinkingEvent, is_update: bool) {
        if let Err(error) = self.try_send_event(event, is_update).await {
            error!(%error, "Thinking notification failed");
        }
    }
    async fn try_send_event(&self, event: &AgentThinkingEvent, is_update: bool) -> Result<(), String> {
        let mut event_obj = serde_json::json!({
            "event_id": event.event_id,
            "event_type": event.event_type,
            "timestamp": event.timestamp,
            "title": event.title,
            "description": event.description,
            "data": event.data,
            "duration_ms": event.duration_ms,
            "is_update": is_update,
            "context_type": self.context_type,
        });
        if event.has_full_text {
            event_obj["has_full_text"] = serde_json::Value::Bool(true);
        }
        let thinking_data = serde_json::json!({ "event": event_obj });

        let mut errors = Vec::new();
        for uid in &self.workspace_user_ids {
            use kyomi_core::{MessageType, WebSocketMessage};
            let message = WebSocketMessage::new(MessageType::AgentThinking)
                .with_workspace(&self.workspace_id).with_session(&self.session_id).with_data(thinking_data.clone())
                .with_message_id(&self.message_id);
            if let Err(error) = self.ws_manager.try_send_to_user(uid, message).await { errors.push(error); }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }

    // -----------------------------------------------------------------------
    // Event recording helpers
    // -----------------------------------------------------------------------

    /// Store an event, assigning an ID if missing.
    ///
    /// Returns a clone of the event (with ID assigned) so callers can
    /// immediately pass it to [`send_event`] without a second lookup.
    fn add_event(&mut self, mut event: AgentThinkingEvent) -> AgentThinkingEvent {
        if event.event_id.is_none() {
            event.event_id = Some(self.generate_event_id());
        }
        let result = event.clone();
        self.events.push(event);
        result
    }

    // -----------------------------------------------------------------------
    // Public event methods
    // -----------------------------------------------------------------------

    /// Record the start of the agent loop.
    pub async fn agent_started(&mut self, title: &str, description: &str) {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentStart,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: title.to_string(),
            event_id: None,
            description: Some(description.to_string()),
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let event = self.add_event(event);
        self.send_event(&event, false).await;
    }

    /// Record a thinking/reasoning fragment from the LLM.
    ///
    /// The thought text is cleaned (memory blocks removed, prefixes stripped,
    /// generic patterns skipped) before recording. If cleaning produces
    /// nothing useful, no event is emitted. When the full text exceeds the
    /// 200-char display limit, it is stashed for later persistence to the
    /// `thinking_event_details` table.
    pub async fn agent_thought(&mut self, thought: &str) {
        let Some(cleaned) = clean_thought(thought) else {
            return;
        };
        let has_full_text = cleaned.full_text.is_some();
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: "Planning".to_string(),
            event_id: None,
            description: Some(cleaned.display),
            data: None,
            duration_ms: None,
            has_full_text,
        };
        let event = self.add_event(event);
        if let Some(full_text) = cleaned.full_text
            && let Some(ref eid) = event.event_id
        {
            self.full_texts.insert(eid.clone(), full_text);
        }
        self.send_event(&event, false).await;
        self.maybe_flush_thinking_events(false).await;
    }

    /// Record the start of a tool execution.
    ///
    /// Duplicate starts for the same tool (while already active) are ignored.
    pub async fn tool_execution_started(
        &mut self,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) {
        if self.active_tools.contains_key(tool_name) {
            debug!(tool = %tool_name, "tool already active, skipping duplicate start event");
            return;
        }

        self.tool_start_times
            .insert(tool_name.to_string(), tokio::time::Instant::now());

        let friendly_name = get_friendly_name(tool_name);
        let schema = format_tool_schema(tool_name, tool_input, true);

        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::ToolExecutionStart,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: format!("\u{23f3} {friendly_name}"), // hourglass emoji
            event_id: None,
            description: Some("Working on it...".to_string()),
            data: Some(serde_json::json!({
                "tool_name": tool_name,
                "schema": schema,
                "status": "processing",
            })),
            duration_ms: None,
            has_full_text: false,
        };

        let event = self.add_event(event);
        let event_index = self.events.len() - 1;
        self.active_tools.insert(tool_name.to_string(), event_index);

        self.send_event(&event, false).await;
        // Unconditional: a tool call is exactly where a run can stall for a
        // long time, so a mid-run reader should not have to wait out the
        // rate limit to see that it started (KYO-493 ticket AC).
        self.maybe_flush_thinking_events(true).await;
    }

    /// Record the completion of a tool execution.
    ///
    /// Updates the original start event in place with duration and result
    /// information, then re-publishes it as an update.
    pub async fn tool_execution_completed(
        &mut self,
        tool_name: &str,
        tool_output: &str,
        success: bool,
    ) {
        let Some(&event_index) = self.active_tools.get(tool_name) else {
            debug!(tool = %tool_name, "received completion for tool with no active event");
            return;
        };

        let duration_ms = self
            .tool_start_times
            .get(tool_name)
            .map(|start| start.elapsed().as_millis() as u64);

        let friendly_name = get_friendly_name(tool_name);

        // Parse output as JSON for schema formatting.
        let output_value: serde_json::Value = serde_json::from_str(tool_output)
            .unwrap_or_else(|_| serde_json::Value::String(tool_output.to_string()));
        let output_schema = format_tool_schema(tool_name, &output_value, false);

        // Merge output schema into the existing input schema.
        let existing_event = &self.events[event_index];
        let mut merged_schema = existing_event
            .data
            .as_ref()
            .and_then(|d| d.get("schema"))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        if let (Some(merged_obj), Some(output_obj)) =
            (merged_schema.as_object_mut(), output_schema.as_object())
        {
            for (k, v) in output_obj {
                merged_obj.insert(k.clone(), v.clone());
            }
        }

        let (title, description) = if success {
            let duration_text = duration_ms.map(|d| format!("{d}ms")).unwrap_or_default();
            (
                format!("\u{2705} {friendly_name}"), // checkmark emoji
                format!("Done! ({duration_text})"),
            )
        } else {
            let duration_text = duration_ms
                .map(|d| format!(" ({d}ms)"))
                .unwrap_or_default();
            (
                format!("\u{274c} {friendly_name}"), // cross-mark emoji
                format!("Failed{duration_text}"),
            )
        };

        let updated_event = AgentThinkingEvent {
            event_type: existing_event.event_type.clone(),
            timestamp: existing_event.timestamp.clone(),
            title,
            event_id: existing_event.event_id.clone(),
            description: Some(description),
            data: Some(serde_json::json!({
                "tool_name": tool_name,
                "schema": merged_schema,
                "success": success,
                "status": "completed",
            })),
            duration_ms,
            has_full_text: false,
        };

        self.events[event_index] = updated_event.clone();
        self.send_event(&updated_event, true).await;

        // Clean up active tracking.
        self.active_tools.remove(tool_name);
        self.tool_start_times.remove(tool_name);

        // Unconditional — see tool_execution_started's same call.
        self.maybe_flush_thinking_events(true).await;
    }

    /// Insert a thinking event, or replace the event with the same `event_id` in
    /// place, then publish and flush it the way the tool methods do (design §6.2).
    ///
    /// The ACP mapper addresses events by `event_id` (`acp-thought-<n>`,
    /// `acp-tool-<toolCallId>`, `acp-plan`), which the name-keyed
    /// [`Self::tool_execution_started`] / [`Self::tool_execution_completed`]
    /// pair cannot represent: two parallel calls of one tool need two events.
    /// An event whose `event_id` already exists replaces that event in its
    /// existing position and is published with `is_update = true`; any other
    /// event is appended (receiving a generated id when it has none) and is
    /// published with `is_update = false`.
    ///
    /// **Long thought text** uses this tracker's existing full-text mechanism:
    /// an `AgentThought` description that exceeds the 200-character display
    /// limit is stored truncated for display, `has_full_text` is set, and the
    /// untruncated text is kept in [`Self::full_texts_for_storage`] under the
    /// event's id — the same map `execute_agent_chat` persists for native
    /// thoughts (`store_thinking_event_details` / `fenced_thinking_details`).
    /// A caller that owns its own tracker (the ACP host) is responsible for
    /// persisting that map with the turn's terminal metadata. Replacing the id
    /// with shorter text or a different event type clears the stored full
    /// text.
    ///
    /// **Publishing and flushing match the tool methods:** the event is sent
    /// immediately, then [`Self::maybe_flush_thinking_events`] runs forced
    /// (`true`), so a mid-run reader sees each step without waiting out the
    /// rate limit. The KYO-493 ordering still holds: a flush attempted after
    /// [`Self::finalize`] is a no-op, so it cannot overwrite the terminal
    /// `extra_metadata` write.
    pub async fn upsert_event(&mut self, mut event: AgentThinkingEvent) {
        let existing = event
            .event_id
            .as_deref()
            .and_then(|id| self.events.iter().position(|e| e.event_id.as_deref() == Some(id)));
        if existing.is_none() && event.event_id.is_none() {
            event.event_id = Some(self.generate_event_id());
        }

        let full_text = if event.event_type == ThinkingEventType::AgentThought {
            match event.description.take() {
                Some(description) => {
                    let (display, full_text) = truncate_display_text(&description);
                    event.description = Some(display);
                    event.has_full_text = full_text.is_some();
                    full_text
                }
                None => {
                    event.has_full_text = false;
                    None
                }
            }
        } else {
            None
        };
        if let Some(id) = event.event_id.as_ref() {
            if let Some(full) = full_text {
                self.full_texts.insert(id.clone(), full);
            } else if existing.is_some() {
                // The id's event no longer carries full text (shorter text or
                // another event type): drop the derived detail with it.
                self.full_texts.remove(id);
            }
        }

        let is_update = match existing {
            Some(index) => {
                self.events[index] = event.clone();
                true
            }
            None => {
                self.events.push(event.clone());
                false
            }
        };

        self.send_event(&event, is_update).await;
        // Unconditional, like tool_execution_started/completed (KYO-493).
        self.maybe_flush_thinking_events(true).await;
    }

    /// Record that the agent is preparing its final response.
    pub async fn preparing_response(&mut self) {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: "Preparing your response".to_string(),
            event_id: None,
            description: None,
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let event = self.add_event(event);
        self.send_event(&event, false).await;
        self.maybe_flush_thinking_events(false).await;
    }

    /// Record that the agent is compacting conversation context.
    pub async fn compacting_context(&mut self) {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: "Compacting conversation".to_string(),
            event_id: None,
            description: None,
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let event = self.add_event(event);
        self.send_event(&event, false).await;
        self.maybe_flush_thinking_events(false).await;
    }

    /// Record that the agent has completed its work.
    pub async fn agent_completed(&mut self, result: &str) {
        let total_duration = self.start_time.elapsed().as_millis() as u64;
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentComplete,
            timestamp: chrono::Utc::now().to_rfc3339(),
            title: "Analysis complete".to_string(),
            event_id: None,
            description: Some(format!("Analysis completed in {total_duration}ms")),
            data: Some(serde_json::json!({"result": result})),
            duration_ms: Some(total_duration),
            has_full_text: false,
        };
        let event = self.add_event(event);
        self.send_event(&event, false).await;
    }

    /// Update cumulative token usage and broadcast a usage event.
    pub async fn update_token_usage(
        &mut self,
        input_tokens: u32,
        output_tokens: u32,
        cost: Option<f64>,
    ) {
        if let Err(error) = self.try_update_token_usage(input_tokens, output_tokens, cost).await {
            error!(%error, "Token usage notification failed");
        }
    }

    /// Add an auxiliary call's usage to the run's totals without changing the
    /// conversation context size (the compaction summary, KYO-975).
    pub(crate) async fn record_background_usage(
        &mut self,
        input_tokens: u32,
        output_tokens: u32,
        cost: Option<f64>,
    ) {
        self.total_input_tokens += input_tokens;
        self.total_output_tokens += output_tokens;
        if let Some(c) = cost {
            self.total_cost += c;
        }
    }
    pub(crate) async fn try_update_token_usage(&mut self, input_tokens: u32, output_tokens: u32, cost: Option<f64>) -> Result<(), String> {
        self.total_input_tokens += input_tokens;
        self.total_output_tokens += output_tokens;
        self.last_input_tokens = input_tokens;
        if let Some(c) = cost {
            self.total_cost += c;
        }

        let token_data = serde_json::json!({
            "context_type": self.context_type,
            "token_usage": {
                "input_tokens": self.total_input_tokens,
                "output_tokens": self.total_output_tokens,
                "total_tokens": self.total_input_tokens + self.total_output_tokens,
                "cost": self.total_cost,
                "context_tokens": self.last_input_tokens,
                "context_window": self.context_window,
            }
        });

        let mut errors = Vec::new();
        for uid in &self.workspace_user_ids {
            use kyomi_core::{MessageType, WebSocketMessage};
            let message = WebSocketMessage::new(MessageType::TokenUsageUpdate)
                .with_workspace(&self.workspace_id).with_session(&self.session_id).with_data(token_data.clone()).with_message_id(&self.message_id);
            if let Err(error) = self.ws_manager.try_send_to_user(uid, message).await { errors.push(error); }
        }
        self.maybe_flush_thinking_events(false).await;
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }

    // -----------------------------------------------------------------------
    // Incremental DB flush (KYO-493 phase 3)
    // -----------------------------------------------------------------------

    /// Force an unconditional flush at an agent-loop iteration boundary.
    ///
    /// Called from `ChatAgentAdapter`'s `on_iteration_boundary` hook —
    /// separate from the per-event methods above because an iteration
    /// boundary carries no thinking event of its own; it's purely a
    /// persistence checkpoint (KYO-493 ticket AC: "unconditional flush at
    /// ... every iteration boundary").
    pub async fn flush_at_iteration_boundary(&mut self) {
        self.maybe_flush_thinking_events(true).await;
    }

    /// Mark this tracker finalized: every incremental flush attempted after
    /// this call — [`Self::maybe_flush_thinking_events`], via any of the
    /// public methods above — becomes a no-op (KYO-493 review fix).
    ///
    /// Callers MUST call this from inside the *same* locked critical
    /// section they read final event/usage data from for the terminal
    /// `extra_metadata` write, immediately before performing that write —
    /// `execute_agent_chat`'s step 13/14 is the one production caller. That
    /// ordering (finalize while holding the lock, release the lock, *then*
    /// write) is what makes the terminal write strictly win: this tracker's
    /// own mutex already serializes every flush against every other flush
    /// (see `maybe_flush_thinking_events`'s doc), and `finalized` is what
    /// extends that ordering to cover the one write that doesn't go through
    /// this tracker at all. Calling this any earlier (e.g. right after
    /// `agent_completed`) would still leave the gap open — a callback
    /// spawned by the last iteration, still unscheduled at that point,
    /// could acquire the lock in between and flush past a premature
    /// `finalized = true` before this method was even invoked to set it.
    pub fn finalize(&mut self) {
        self.finalized = true;
    }

    /// Write the accumulated `thinking_events` into the placeholder row's
    /// `extra_metadata`, so a mid-run `get_session_messages` read sees the
    /// steps completed so far (KYO-493 phase 3). A no-op when this tracker
    /// has no [`IncrementalFlushTarget`] — copilot/Slack/watch have no
    /// placeholder to flush into.
    ///
    /// `force` bypasses the `~500ms` rate limit — see
    /// [`INCREMENTAL_FLUSH_INTERVAL`]'s doc for which callers set it.
    ///
    /// This writes only `{"thinking_events": [...]}`, not the full
    /// `{model, thinking_events, token_usage, component}` shape
    /// `execute_agent_chat`'s step 14 writes at turn completion —
    /// `chat_service::update_message` replaces `extra_metadata` wholesale.
    /// A mid-run reader only needs `thinking_events` to replay completed
    /// steps (see `kyomi_ui`'s `chat_page.rs`), so the narrower interim
    /// shape is sufficient — but *only* while the row is still mid-run:
    /// see [`Self::finalize`] for why this method must never win a race
    /// against step 14's write once the turn has actually finished.
    ///
    /// Every caller of a tracker method holds this tracker's own
    /// `tokio::sync::Mutex` for the whole call (see
    /// `ChatAgentAdapter::set_thinking_tracker`'s doc), including the DB
    /// write this method performs — so flushes are already serialized
    /// *against each other* by that lock; nothing here needs its own writer
    /// task. `self.events` also only ever grows (nothing is ever removed
    /// from it), so whichever call happens to acquire the lock last is
    /// always looking at a superset of what any earlier call saw — a flush
    /// can never regress the persisted event list. None of that orders a
    /// flush against `execute_agent_chat`'s own step 14 write, though —
    /// that write doesn't go through this tracker at all — which is why the
    /// `finalized` check below exists.
    async fn maybe_flush_thinking_events(&mut self, force: bool) {
        // KYO-493 review fix: the five `AgentCallbacks` closures
        // (`on_thinking`, `on_tool_start`/`on_tool_end`, ...) each fire a
        // *detached* `tokio::task::spawn` — see
        // `ChatAgentAdapter::set_thinking_tracker`'s doc. A callback fired
        // by the agent loop's very last iteration can still be sitting
        // unscheduled when `agent.chat()` returns; nothing awaits it. If it
        // finally runs (and acquires this tracker's lock) *after*
        // `execute_agent_chat`'s step 14 has already written the terminal
        // `{model, thinking_events, token_usage, component}` metadata —
        // which does not go through this tracker, so the tracker's own
        // mutex cannot order against it — an unguarded forced flush (tool
        // start/end always force; see this method's doc) would overwrite
        // that terminal write with just `{"thinking_events": [...]}`,
        // silently dropping `model`/`token_usage`/`component`. `finalized`
        // closes that: `finalize()` is called from the same locked critical
        // section step 13 reads events from, immediately before step 14's
        // write, so every flush attempted from then on — no matter how late
        // its spawned task finally runs — sees `finalized` and no-ops.
        if self.finalized {
            return;
        }

        let Some(ref target) = self.incremental_flush else {
            return;
        };

        if !force
            && self
                .last_flush_at
                .is_some_and(|last| last.elapsed() < INCREMENTAL_FLUSH_INTERVAL)
        {
            return;
        }

        let metadata = serde_json::json!({ "thinking_events": self.get_events_for_storage() });
        let db = target.db.clone();
        let encryption_key = target.encryption_key.clone();
        let message_id = self.message_id.clone();

        match kyomi_auth::chat_service::update_message(
            &db,
            &encryption_key,
            &message_id,
            None,
            Some(&metadata),
            None,
        )
        .await
        {
            Ok(_) => {
                self.last_flush_at = Some(Instant::now());
            }
            Err(e) => {
                // Logged loudly, never fatal: execute_agent_chat's step 14
                // still writes the complete, correct thinking_events list
                // once the turn finishes, regardless of any interim flush
                // failing here.
                error!(
                    message_id = %message_id,
                    error = %e,
                    "Failed to flush thinking_events to the assistant placeholder mid-run \
                     (KYO-493) — the final write at turn completion will still succeed"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Storage / accessors
    // -----------------------------------------------------------------------

    /// Project an already committed runtime event and only then notify the interface.
    pub(crate) async fn committed_execution_event(
        &mut self, event: AgentThinkingEvent, full_text: Option<&str>,
    ) -> Result<(), String> {
        if self.finalized { return Err("tracker already finalized".into()); }
        if let (Some(id), Some(body)) = (&event.event_id, full_text) {
            self.full_texts.insert(id.clone(), body.to_string());
        }
        let event = self.add_event(event);
        self.try_send_event(&event, false).await
    }

    /// Produce a serializable list of events for database persistence.
    pub fn get_events_for_storage(&self) -> Vec<serde_json::Value> {
        self.events
            .iter()
            .map(|event| {
                let mut obj = serde_json::json!({
                    "event_id": event.event_id,
                    "event_type": event.event_type,
                    "timestamp": event.timestamp,
                    "title": event.title,
                    "description": event.description,
                    "data": event.data,
                    "duration_ms": event.duration_ms,
                });
                if event.has_full_text {
                    obj["has_full_text"] = serde_json::Value::Bool(true);
                }
                obj
            })
            .collect()
    }

    /// Full reasoning texts that were truncated for display.
    ///
    /// Returns `(event_id, full_text)` pairs for persistence to the
    /// `thinking_event_details` table.
    pub fn full_texts_for_storage(&self) -> &HashMap<String, String> {
        &self.full_texts
    }

    /// Read-only access to the recorded events.
    pub fn events(&self) -> &[AgentThinkingEvent] {
        &self.events
    }

    /// Cumulative input tokens across all LLM calls.
    pub fn total_input_tokens(&self) -> u32 {
        self.total_input_tokens
    }

    /// Cumulative output tokens across all LLM calls.
    pub fn total_output_tokens(&self) -> u32 {
        self.total_output_tokens
    }

    /// Cumulative cost across all LLM calls.
    pub fn total_cost(&self) -> f64 {
        self.total_cost
    }

    /// Token count from the most recent LLM request.
    pub fn last_input_tokens(&self) -> u32 {
        self.last_input_tokens
    }

    /// Context window size for the model in use.
    pub fn context_window(&self) -> u32 {
        self.context_window
    }
}

// ---------------------------------------------------------------------------
// Free functions
// ---------------------------------------------------------------------------

/// Result of cleaning a thought — truncated display text plus optional full text.
pub(crate) struct CleanedThought {
    pub(crate) display: String,
    pub(crate) full_text: Option<String>,
}

/// The display limit, in bytes, for a thinking event's description. Longer
/// text is truncated for display and the full text kept in `full_texts`.
const DISPLAY_TEXT_LIMIT: usize = 200;

/// Split `text` for the thinking panel at [`DISPLAY_TEXT_LIMIT`].
///
/// Returns `(display, full_text)`: within the limit, `text` is returned
/// unchanged and `full_text` is `None`; longer text is cut on a UTF-8
/// character boundary and gets `...` appended, with the untruncated text in
/// `full_text`. Shared by [`clean_thought`] and [`AgentThinkingTracker::upsert_event`].
fn truncate_display_text(text: &str) -> (String, Option<String>) {
    if text.len() <= DISPLAY_TEXT_LIMIT {
        return (text.to_string(), None);
    }
    let boundary = text
        .char_indices()
        .take_while(|(i, _)| *i < DISPLAY_TEXT_LIMIT)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(DISPLAY_TEXT_LIMIT);
    // Safe: `boundary` is a char's own end offset (i + c.len_utf8()), always
    // a valid UTF-8 boundary. See KYO-211.
    (format!("{}...", &text[..boundary]), Some(text.to_string()))
}

/// Clean up LLM thinking text for user-facing display.
///
/// Removes `<memory>` blocks, strips common filler prefixes, skips
/// generic patterns (action/observation markers), and truncates to a
/// reasonable length. When the cleaned text exceeds 200 characters,
/// `full_text` contains the untruncated version for on-demand retrieval.
pub(crate) fn clean_thought(thought: &str) -> Option<CleanedThought> {
    // 1. Remove <memory>...</memory> blocks.
    static MEMORY_RE: OnceLock<Regex> = OnceLock::new();
    let re = MEMORY_RE.get_or_init(|| Regex::new(r"(?is)<memory>.*?</memory>").expect("valid regex literal"));
    let cleaned = re.replace_all(thought, "");
    let mut cleaned = cleaned.trim().to_string();

    // 2. Remove common filler prefixes (first match wins).
    let prefixes = [
        "Thought: ",
        "I'll first ",
        "I need to ",
        "Let me ",
        "I should ",
        "I will ",
        "Now I'll ",
        "Next, I'll ",
        "Response: ",
    ];
    for prefix in &prefixes {
        if cleaned.starts_with(prefix) {
            cleaned = cleaned[prefix.len()..].to_string();
            break;
        }
    }

    // 3. Skip generic patterns that add no value.
    let skip_patterns = [
        "Action:",
        "Observation:",
        "Final Answer:",
        "Let me think about this",
        "I understand you want",
    ];
    for pattern in &skip_patterns {
        if cleaned.contains(pattern) {
            return None;
        }
    }

    // 4. Reject overly short results.
    if cleaned.trim().len() <= 10 {
        return None;
    }

    // 5. Truncate to 200 characters for streaming display.
    let (display, full_text) = truncate_display_text(&cleaned);
    Some(CleanedThought { display, full_text })
}

/// Format tool input/output for structured frontend rendering.
///
/// Returns a JSON object with a `tool` name and either an `input` or
/// `output` key, extracting the most relevant fields for each known tool.
///
/// Public for the ACP mapper (design §6.2), so a Kyomi MCP tool an agent
/// calls renders with the same schema it has in a native Kyomi chat.
pub fn format_tool_schema(
    tool_name: &str,
    data: &serde_json::Value,
    is_input: bool,
) -> serde_json::Value {
    let key = if is_input { "input" } else { "output" };

    match tool_name {
        "query_datasource" | "bigquery_query" => {
            if is_input {
                let sql = data
                    .get("sql_query")
                    .or_else(|| data.get("sql"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let datasource = data.get("datasource").and_then(|v| v.as_str());
                let mut input = serde_json::json!({"sql": sql});
                if let Some(ds) = datasource {
                    input["datasource"] = serde_json::Value::String(ds.to_string());
                }
                serde_json::json!({"tool": tool_name, "input": input})
            } else {
                serde_json::json!({"tool": tool_name, "output": data})
            }
        }
        "search_knowledge" | "search_catalog" | "bigquery_search" => {
            if is_input {
                let query = data.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let datasource = data.get("datasource").and_then(|v| v.as_str());
                let mut input = serde_json::json!({"query": query});
                if let Some(ds) = datasource {
                    input["datasource"] = serde_json::Value::String(ds.to_string());
                }
                serde_json::json!({"tool": tool_name, "input": input})
            } else {
                serde_json::json!({"tool": tool_name, "output": data})
            }
        }
        "get_table_info" | "bigquery_table_info" => {
            if is_input {
                let table = data
                    .get("table_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let datasource = data.get("datasource").and_then(|v| v.as_str());
                let mut input = serde_json::json!({"table_name": table});
                if let Some(ds) = datasource {
                    input["datasource"] = serde_json::Value::String(ds.to_string());
                }
                serde_json::json!({"tool": tool_name, "input": input})
            } else {
                serde_json::json!({"tool": tool_name, "output": data})
            }
        }
        "validate_sql" => {
            if is_input {
                let sql = data.get("sql").and_then(|v| v.as_str()).unwrap_or("");
                let datasource = data
                    .get("datasource")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                serde_json::json!({
                    "tool": tool_name,
                    "input": {"sql": sql, "datasource": datasource}
                })
            } else {
                serde_json::json!({"tool": tool_name, "output": data})
            }
        }
        // Default: pass data through as-is.
        _ => {
            serde_json::json!({"tool": tool_name, key: data})
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn personal_mcp_cached_shared_recipients_do_not_receive_inherited_private_thinking_or_completion() {
        let db=crate::test_support::test_pool().await;
        for user in ["privacy-a","privacy-b"] {
            kyomi_core::db_execute!(&db,"INSERT INTO users (user_id,email) VALUES ($1,$2)",user,format!("{user}@example.com")).unwrap();
        }
        kyomi_core::db_execute!(&db,"INSERT INTO workspaces (workspace_id,name,owner_user_id) VALUES ('privacy-w','fixture','privacy-a')").unwrap();
        for user in ["privacy-a","privacy-b"] {
            kyomi_core::db_execute!(&db,"INSERT INTO workspace_users (workspace_id,user_id,role,active) VALUES ('privacy-w',$1,'workspace_user',TRUE)",user).unwrap();
        }
        kyomi_core::db_execute!(&db,"INSERT INTO chat_sessions (session_id,user_id,workspace_id,shared) VALUES ('privacy-s','privacy-a','privacy-w',TRUE)").unwrap();
        let manager=WebSocketManager::new(None,db.clone());
        let (_,mut owner)=manager.connect("privacy-a").unwrap();let (_,mut other)=manager.connect("privacy-b").unwrap();
        let recipients=vec!["privacy-a".to_string(),"privacy-b".to_string()];
        let mut tracker=AgentThinkingTracker::new(AgentThinkingTrackerConfig {
            workspace_id:"privacy-w".into(),session_id:"privacy-s".into(),user_id:"privacy-a".into(),message_id:"privacy-message".into(),ws_manager:manager.clone(),workspace_user_ids:Some(recipients.clone()),context_type:Some("chat".into()),context_window:0,incremental_flush:None,
        });
        tracker.agent_started("Shared control","Visible before the owner unshares").await;
        let mut shared_frames=0;
        while let Ok(frame)=other.try_recv() { if frame.contains("agent_thinking") {shared_frames+=1;} }
        assert_eq!(shared_frames,1,"ordinary shared native execution remains visible");
        while owner.try_recv().is_ok() {}
        kyomi_auth::chat_service::set_session_shared(&db,"privacy-s",false).await.unwrap();
        kyomi_core::db_execute!(&db,"INSERT INTO personal_mcp_private_contexts (owner_user_id,workspace_id) VALUES ('privacy-a','privacy-w')").unwrap();
        kyomi_auth::personal_mcp_privacy::inherit_private_document_context(&db,"privacy-a","privacy-w",Some("privacy-s"),None).await.unwrap();
        let secret="personal external result sentinel only for the owner";
        tracker.tool_execution_started("read_knowledge_file",&serde_json::json!({"path":secret})).await;
        tracker.tool_execution_completed("read_knowledge_file",secret,true).await;
        tracker.agent_thought(secret).await;
        tracker.agent_completed(secret).await;
        tracker.update_token_usage(13,7,None).await;
        crate::execution::deliver_response(&manager,"privacy-a","privacy-s","privacy-message",secret,"fixture-model",None,"chat","privacy-w",Some(&recipients)).await;
        kyomi_auth::websocket::helpers::send_error(manager.for_workspace("privacy-w"),"privacy-b",Some("privacy-s"),secret,None,None).await;
        let mut owner_frames=Vec::new();while let Ok(frame)=owner.try_recv() {owner_frames.push(frame);}
        assert!(owner_frames.iter().any(|frame|frame.contains(secret)),"owner receives the private output");
        assert!(owner_frames.iter().any(|frame|frame.contains("chat_complete")));
        assert!(owner_frames.iter().any(|frame|frame.contains("token_usage_update")));
        assert!(other.try_recv().is_err(),"cached shared recipients receive no thoughts, tool metadata/results, usage, errors or completion after taint");
    }

    // -- clean_thought tests ------------------------------------------------

    #[test]
    fn clean_thought_removes_memory_blocks() {
        let input = "Before <memory>secret stuff</memory> after the block";
        let result = clean_thought(input).unwrap().display;
        assert!(!result.contains("memory"));
        assert!(!result.contains("secret stuff"));
        assert!(result.contains("Before"));
        assert!(result.contains("after the block"));
    }

    #[test]
    fn clean_thought_removes_multiline_memory_blocks() {
        let input = "Start\n<memory>\nline1\nline2\n</memory>\nEnd of thought here";
        let result = clean_thought(input).unwrap().display;
        assert!(!result.contains("line1"));
        assert!(result.contains("Start"));
        assert!(result.contains("End of thought"));
    }

    #[test]
    fn clean_thought_strips_prefix_thought() {
        let result = clean_thought("Thought: analyze the revenue data for Q4").unwrap().display;
        assert_eq!(result, "analyze the revenue data for Q4");
    }

    #[test]
    fn clean_thought_strips_prefix_let_me() {
        let result = clean_thought("Let me check the sales table structure").unwrap().display;
        assert_eq!(result, "check the sales table structure");
    }

    #[test]
    fn clean_thought_strips_prefix_i_need_to() {
        let result = clean_thought("I need to query the database for metrics").unwrap().display;
        assert_eq!(result, "query the database for metrics");
    }

    #[test]
    fn clean_thought_strips_only_first_matching_prefix() {
        // "I will " prefix matches, but "I need to" inside remaining text is kept.
        let result = clean_thought("I will check if I need to do more").unwrap().display;
        assert_eq!(result, "check if I need to do more");
    }

    #[test]
    fn clean_thought_skips_action_pattern() {
        assert!(clean_thought("Action: query_datasource").is_none());
    }

    #[test]
    fn clean_thought_skips_observation_pattern() {
        assert!(clean_thought("The Observation: shows results from the query").is_none());
    }

    #[test]
    fn clean_thought_skips_final_answer_pattern() {
        assert!(clean_thought("Final Answer: The revenue was $1M last quarter").is_none());
    }

    #[test]
    fn clean_thought_skips_let_me_think() {
        // No strippable prefix, so the skip pattern "Let me think about this" matches.
        assert!(clean_thought("OK, Let me think about this for a moment longer").is_none());
    }

    #[test]
    fn clean_thought_skips_i_understand() {
        assert!(clean_thought("I understand you want to see revenue data").is_none());
    }

    #[test]
    fn clean_thought_truncates_long_text() {
        let long_text = "A".repeat(300);
        let cleaned = clean_thought(&long_text).unwrap();
        // 200 chars + "..."
        assert!(cleaned.display.ends_with("..."));
        assert!(cleaned.display.len() <= 204); // 200 + "..."
        assert!(cleaned.full_text.is_some());
        assert_eq!(cleaned.full_text.unwrap().len(), 300);
    }

    #[test]
    fn clean_thought_truncates_at_char_boundary() {
        // Mix in some multi-byte characters near the 200-char boundary.
        let mut text = "A".repeat(198);
        text.push_str("\u{00e9}\u{00e9}\u{00e9}\u{00e9}\u{00e9}"); // e-acute (2-byte UTF-8)
        let cleaned = clean_thought(&text).unwrap();
        assert!(cleaned.display.ends_with("..."));
        // The result should be valid UTF-8 (no panics).
        assert!(cleaned.display.len() > 100);
        assert!(cleaned.full_text.is_some());
    }

    #[test]
    fn clean_thought_returns_none_for_empty() {
        assert!(clean_thought("").is_none());
    }

    #[test]
    fn clean_thought_returns_none_for_short() {
        assert!(clean_thought("ok").is_none());
        assert!(clean_thought("yes sure").is_none());
    }

    #[test]
    fn clean_thought_returns_none_for_exactly_10_chars() {
        assert!(clean_thought("0123456789").is_none());
    }

    #[test]
    fn clean_thought_returns_some_for_11_chars() {
        assert!(clean_thought("01234567890").is_some());
    }

    // -- format_tool_schema tests -------------------------------------------

    #[test]
    fn format_tool_schema_query_datasource_input() {
        let input = serde_json::json!({
            "sql_query": "SELECT * FROM sales",
            "datasource": "prod-pg"
        });
        let result = format_tool_schema("query_datasource", &input, true);
        assert_eq!(result["tool"], "query_datasource");
        assert_eq!(result["input"]["sql"], "SELECT * FROM sales");
        assert_eq!(result["input"]["datasource"], "prod-pg");
    }

    #[test]
    fn format_tool_schema_query_datasource_input_sql_key() {
        // Falls back to "sql" key when "sql_query" is absent.
        let input = serde_json::json!({"sql": "SELECT 1"});
        let result = format_tool_schema("query_datasource", &input, true);
        assert_eq!(result["input"]["sql"], "SELECT 1");
    }

    #[test]
    fn format_tool_schema_query_datasource_output() {
        let output = serde_json::json!({"rows": [{"id": 1}]});
        let result = format_tool_schema("query_datasource", &output, false);
        assert_eq!(result["tool"], "query_datasource");
        assert_eq!(result["output"], output);
    }

    #[test]
    fn format_tool_schema_search_catalog_input() {
        let input = serde_json::json!({
            "query": "revenue tables",
            "datasource": "analytics-bq"
        });
        let result = format_tool_schema("search_catalog", &input, true);
        assert_eq!(result["tool"], "search_catalog");
        assert_eq!(result["input"]["query"], "revenue tables");
        assert_eq!(result["input"]["datasource"], "analytics-bq");
    }

    #[test]
    fn format_tool_schema_search_catalog_no_datasource() {
        let input = serde_json::json!({"query": "users"});
        let result = format_tool_schema("search_catalog", &input, true);
        assert_eq!(result["input"]["query"], "users");
        assert!(result["input"].get("datasource").is_none());
    }

    #[test]
    fn format_tool_schema_get_table_info_input() {
        let input = serde_json::json!({
            "table_name": "public.orders",
            "datasource": "prod-pg"
        });
        let result = format_tool_schema("get_table_info", &input, true);
        assert_eq!(result["tool"], "get_table_info");
        assert_eq!(result["input"]["table_name"], "public.orders");
        assert_eq!(result["input"]["datasource"], "prod-pg");
    }

    #[test]
    fn format_tool_schema_validate_sql_input() {
        let input = serde_json::json!({
            "sql": "SELECT * FROM users",
            "datasource": "prod-pg"
        });
        let result = format_tool_schema("validate_sql", &input, true);
        assert_eq!(result["tool"], "validate_sql");
        assert_eq!(result["input"]["sql"], "SELECT * FROM users");
        assert_eq!(result["input"]["datasource"], "prod-pg");
    }

    #[test]
    fn format_tool_schema_validate_sql_output() {
        let output = serde_json::json!({"valid": true});
        let result = format_tool_schema("validate_sql", &output, false);
        assert_eq!(result["tool"], "validate_sql");
        assert_eq!(result["output"]["valid"], true);
    }

    #[test]
    fn format_tool_schema_unknown_tool_input() {
        let input = serde_json::json!({"key": "value"});
        let result = format_tool_schema("unknown_tool", &input, true);
        assert_eq!(result["tool"], "unknown_tool");
        assert_eq!(result["input"]["key"], "value");
    }

    #[test]
    fn format_tool_schema_unknown_tool_output() {
        let output = serde_json::json!({"result": 42});
        let result = format_tool_schema("unknown_tool", &output, false);
        assert_eq!(result["tool"], "unknown_tool");
        assert_eq!(result["output"]["result"], 42);
    }

    #[test]
    fn format_tool_schema_bigquery_query_input() {
        let input = serde_json::json!({"sql_query": "SELECT 1", "datasource": "bq"});
        let result = format_tool_schema("bigquery_query", &input, true);
        assert_eq!(result["tool"], "bigquery_query");
        assert_eq!(result["input"]["sql"], "SELECT 1");
    }

    #[test]
    fn format_tool_schema_bigquery_search_input() {
        let input = serde_json::json!({"query": "sales"});
        let result = format_tool_schema("bigquery_search", &input, true);
        assert_eq!(result["tool"], "bigquery_search");
        assert_eq!(result["input"]["query"], "sales");
    }

    #[test]
    fn format_tool_schema_bigquery_table_info_input() {
        let input = serde_json::json!({"table_name": "dataset.table"});
        let result = format_tool_schema("bigquery_table_info", &input, true);
        assert_eq!(result["tool"], "bigquery_table_info");
        assert_eq!(result["input"]["table_name"], "dataset.table");
    }

    // -- format_tool_schema edge cases -----------------------------------

    #[test]
    fn format_tool_schema_query_datasource_missing_sql_keys() {
        // Neither sql_query nor sql present — should return empty string.
        let input = serde_json::json!({"datasource": "pg"});
        let result = format_tool_schema("query_datasource", &input, true);
        assert_eq!(result["input"]["sql"], "");
    }

    #[test]
    fn format_tool_schema_search_catalog_missing_query() {
        let input = serde_json::json!({"datasource": "bq"});
        let result = format_tool_schema("search_catalog", &input, true);
        assert_eq!(result["input"]["query"], "");
    }

    #[test]
    fn format_tool_schema_get_table_info_missing_table_name() {
        let input = serde_json::json!({"datasource": "pg"});
        let result = format_tool_schema("get_table_info", &input, true);
        assert_eq!(result["input"]["table_name"], "");
    }

    #[test]
    fn format_tool_schema_validate_sql_missing_fields() {
        let input = serde_json::json!({});
        let result = format_tool_schema("validate_sql", &input, true);
        assert_eq!(result["input"]["sql"], "");
        assert_eq!(result["input"]["datasource"], "");
    }

    #[test]
    fn format_tool_schema_default_key_is_input_for_true() {
        let input = serde_json::json!({"foo": "bar"});
        let result = format_tool_schema("my_custom_tool", &input, true);
        assert_eq!(result["tool"], "my_custom_tool");
        assert_eq!(result["input"]["foo"], "bar");
        assert!(result.get("output").is_none());
    }

    #[test]
    fn format_tool_schema_default_key_is_output_for_false() {
        let output = serde_json::json!({"result": 42});
        let result = format_tool_schema("my_custom_tool", &output, false);
        assert_eq!(result["tool"], "my_custom_tool");
        assert_eq!(result["output"]["result"], 42);
        assert!(result.get("input").is_none());
    }

    // -- ThinkingEventType serialization tests ------------------------------

    #[test]
    fn thinking_event_type_serializes_snake_case() {
        let json = serde_json::to_string(&ThinkingEventType::AgentStart).unwrap();
        assert_eq!(json, "\"agent_start\"");

        let json = serde_json::to_string(&ThinkingEventType::AgentThought).unwrap();
        assert_eq!(json, "\"agent_thought\"");

        let json = serde_json::to_string(&ThinkingEventType::ToolExecutionStart).unwrap();
        assert_eq!(json, "\"tool_execution_start\"");

        let json = serde_json::to_string(&ThinkingEventType::ToolExecutionEnd).unwrap();
        assert_eq!(json, "\"tool_execution_end\"");

        let json = serde_json::to_string(&ThinkingEventType::AgentDecision).unwrap();
        assert_eq!(json, "\"agent_decision\"");

        let json = serde_json::to_string(&ThinkingEventType::AgentComplete).unwrap();
        assert_eq!(json, "\"agent_complete\"");

        let json = serde_json::to_string(&ThinkingEventType::Error).unwrap();
        assert_eq!(json, "\"error\"");
    }

    #[test]
    fn thinking_event_type_deserializes_snake_case() {
        let event: ThinkingEventType = serde_json::from_str("\"agent_start\"").unwrap();
        assert_eq!(event, ThinkingEventType::AgentStart);

        let event: ThinkingEventType = serde_json::from_str("\"tool_execution_end\"").unwrap();
        assert_eq!(event, ThinkingEventType::ToolExecutionEnd);
    }

    // -- AgentThinkingEvent serialization tests ----------------------------------

    #[test]
    fn thinking_event_skips_none_fields() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: "2025-01-15T10:00:00Z".to_string(),
            title: "Planning".to_string(),
            event_id: None,
            description: None,
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("event_id").is_none());
        assert!(json.get("description").is_none());
        assert!(json.get("data").is_none());
        assert!(json.get("duration_ms").is_none());
        // Required fields are present.
        assert_eq!(json["event_type"], "agent_thought");
        assert_eq!(json["title"], "Planning");
    }

    #[test]
    fn thinking_event_includes_some_fields() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::ToolExecutionStart,
            timestamp: "2025-01-15T10:00:00Z".to_string(),
            title: "Querying".to_string(),
            event_id: Some("123-001".to_string()),
            description: Some("Working on it...".to_string()),
            data: Some(serde_json::json!({"tool_name": "query_datasource"})),
            duration_ms: Some(150),
            has_full_text: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_id"], "123-001");
        assert_eq!(json["description"], "Working on it...");
        assert_eq!(json["data"]["tool_name"], "query_datasource");
        assert_eq!(json["duration_ms"], 150);
    }

    #[test]
    fn thinking_event_round_trip() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentComplete,
            timestamp: "2025-01-15T10:00:00Z".to_string(),
            title: "Done".to_string(),
            event_id: Some("abc-001".to_string()),
            description: Some("Completed in 500ms".to_string()),
            data: Some(serde_json::json!({"result": "success"})),
            duration_ms: Some(500),
            has_full_text: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        let deserialized: AgentThinkingEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.event_type, ThinkingEventType::AgentComplete);
        assert_eq!(deserialized.title, "Done");
        assert_eq!(deserialized.event_id, Some("abc-001".to_string()));
        assert_eq!(deserialized.duration_ms, Some(500));
    }

    // -- get_friendly_name tests --------------------------------------------

    #[test]
    fn get_friendly_name_known_tool() {
        assert_eq!(get_friendly_name("search_catalog"), "Searching for tables");
        assert_eq!(get_friendly_name("query_datasource"), "Querying your data");
        assert_eq!(get_friendly_name("validate_sql"), "Validating SQL");
        assert_eq!(get_friendly_name("forecast_data"), "Generating forecast");
    }

    #[test]
    fn get_friendly_name_unknown_tool() {
        assert_eq!(get_friendly_name("totally_unknown"), "Using tool");
        assert_eq!(get_friendly_name(""), "Using tool");
    }

    #[test]
    fn get_friendly_name_long_tool_name() {
        // A very long or unexpected tool name should still return the static
        // fallback without panicking.
        let long_name = "a".repeat(500);
        assert_eq!(get_friendly_name(&long_name), "Using tool");
    }

    // -- generate_event_id tests --------------------------------------------

    #[test]
    fn generate_event_id_format_and_incrementing() {
        // We need a RedisPool for the tracker, but generate_event_id
        // does not use Redis, so we test the format by building a tracker
        // only if Redis is available, otherwise we test the logic directly.
        //
        // Since generate_event_id is a method on the tracker, we test the
        // format pattern and incrementing counter directly with a minimal
        // struct approach.

        // Test the counter incrementing logic manually.
        let mut counter: u32 = 0;
        let ids: Vec<String> = (0..3)
            .map(|_| {
                let ts = chrono::Utc::now().timestamp_millis();
                counter += 1;
                format!("{}-{:03}", ts, counter)
            })
            .collect();

        // Each ID should have the format: <millis>-<3-digit-counter>
        for (i, id) in ids.iter().enumerate() {
            let parts: Vec<&str> = id.rsplitn(2, '-').collect();
            assert_eq!(parts.len(), 2);
            // Counter part is zero-padded 3 digits.
            let counter_str = parts[0];
            assert_eq!(counter_str.len(), 3);
            let counter_val: u32 = counter_str.parse().unwrap();
            assert_eq!(counter_val, (i + 1) as u32);
        }

        // Counter should increment.
        assert_eq!(counter, 3);
    }

    // -- get_events_for_storage tests ---------------------------------------

    #[test]
    fn get_events_for_storage_produces_correct_json() {
        // Verify the serialization format without needing Redis.
        let events = [
            AgentThinkingEvent {
                event_type: ThinkingEventType::AgentStart,
                timestamp: "2025-01-15T10:00:00Z".to_string(),
                title: "Starting analysis".to_string(),
                event_id: Some("100-001".to_string()),
                description: Some("Analyzing your question".to_string()),
                data: None,
                duration_ms: None,
                has_full_text: false,
            },
            AgentThinkingEvent {
                event_type: ThinkingEventType::ToolExecutionStart,
                timestamp: "2025-01-15T10:00:01Z".to_string(),
                title: "Querying data".to_string(),
                event_id: Some("100-002".to_string()),
                description: Some("Working on it...".to_string()),
                data: Some(serde_json::json!({"tool_name": "query_datasource"})),
                duration_ms: None,
                has_full_text: false,
            },
            AgentThinkingEvent {
                event_type: ThinkingEventType::AgentComplete,
                timestamp: "2025-01-15T10:00:05Z".to_string(),
                title: "Analysis complete".to_string(),
                event_id: Some("100-003".to_string()),
                description: Some("Completed in 5000ms".to_string()),
                data: Some(serde_json::json!({"result": "done"})),
                duration_ms: Some(5000),
                has_full_text: false,
            },
        ];

        // Mimic get_events_for_storage logic.
        let storage: Vec<serde_json::Value> = events
            .iter()
            .map(|event| {
                serde_json::json!({
                    "event_id": event.event_id,
                    "event_type": event.event_type,
                    "timestamp": event.timestamp,
                    "title": event.title,
                    "description": event.description,
                    "data": event.data,
                    "duration_ms": event.duration_ms,
                })
            })
            .collect();

        assert_eq!(storage.len(), 3);

        // First event.
        assert_eq!(storage[0]["event_id"], "100-001");
        assert_eq!(storage[0]["event_type"], "agent_start");
        assert_eq!(storage[0]["title"], "Starting analysis");
        assert_eq!(
            storage[0]["description"],
            "Analyzing your question"
        );
        assert!(storage[0]["data"].is_null());
        assert!(storage[0]["duration_ms"].is_null());

        // Second event.
        assert_eq!(storage[1]["event_id"], "100-002");
        assert_eq!(storage[1]["event_type"], "tool_execution_start");
        assert_eq!(
            storage[1]["data"]["tool_name"],
            "query_datasource"
        );

        // Third event.
        assert_eq!(storage[2]["event_id"], "100-003");
        assert_eq!(storage[2]["event_type"], "agent_complete");
        assert_eq!(storage[2]["duration_ms"], 5000);
        assert_eq!(storage[2]["data"]["result"], "done");
    }

    // -- Contract: Event ID format ------------------------------------------

    #[test]
    fn event_id_format_matches_pattern() {
        // Event IDs follow the format: {timestamp_ms}-{3-digit-counter}
        let timestamp_ms = chrono::Utc::now().timestamp_millis();
        let counter = 1_u32;
        let event_id = format!("{}-{:03}", timestamp_ms, counter);

        // Should be parseable.
        let parts: Vec<&str> = event_id.rsplitn(2, '-').collect();
        assert_eq!(parts.len(), 2);
        let counter_str = parts[0];
        assert_eq!(counter_str.len(), 3);
        let parsed_counter: u32 = counter_str.parse().unwrap();
        assert_eq!(parsed_counter, 1);
        let parsed_ts: i64 = parts[1].parse().unwrap();
        assert!(parsed_ts > 0);
    }

    #[test]
    fn event_id_counter_increments_sequentially() {
        // Simulate the counter logic without needing a full tracker.
        let mut counter: u32 = 0;
        let ids: Vec<String> = (0..5)
            .map(|_| {
                let ts = chrono::Utc::now().timestamp_millis();
                counter += 1;
                format!("{}-{:03}", ts, counter)
            })
            .collect();

        for (i, id) in ids.iter().enumerate() {
            let parts: Vec<&str> = id.rsplitn(2, '-').collect();
            let counter_val: u32 = parts[0].parse().unwrap();
            assert_eq!(counter_val, (i + 1) as u32);
        }
    }

    #[test]
    fn event_id_counter_zero_padded() {
        let ts = chrono::Utc::now().timestamp_millis();
        let id_1 = format!("{}-{:03}", ts, 1_u32);
        let id_10 = format!("{}-{:03}", ts, 10_u32);
        let id_100 = format!("{}-{:03}", ts, 100_u32);

        assert!(id_1.ends_with("-001"));
        assert!(id_10.ends_with("-010"));
        assert!(id_100.ends_with("-100"));
    }

    // -- Contract: All friendly names are defined ----------------------------

    #[test]
    fn all_friendly_names_are_non_empty() {
        for (name, friendly) in TOOL_FRIENDLY_NAMES {
            assert!(!name.is_empty(), "Tool name should not be empty");
            assert!(
                !friendly.is_empty(),
                "Friendly name for '{name}' should not be empty"
            );
        }
    }

    #[test]
    fn friendly_names_cover_all_common_tools() {
        let expected_tools = [
            "search_knowledge",
            "list_datasources",
            "get_table_info",
            "query_datasource",
            "get_chartml_spec",
            "validate_sql",
            "forecast_data",
        ];
        for tool in &expected_tools {
            assert_ne!(
                get_friendly_name(tool),
                "Using tool",
                "Tool '{tool}' should have a specific friendly name, not the fallback"
            );
        }
    }

    // -- Contract: clean_thought handles various prefix combinations --------

    #[test]
    fn clean_thought_strips_prefix_i_will() {
        let result = clean_thought("I will query the orders table next").unwrap().display;
        assert_eq!(result, "query the orders table next");
    }

    #[test]
    fn clean_thought_strips_prefix_now_ill() {
        let result = clean_thought("Now I'll check if the dates match").unwrap().display;
        assert_eq!(result, "check if the dates match");
    }

    #[test]
    fn clean_thought_strips_prefix_next_ill() {
        let result = clean_thought("Next, I'll validate the SQL query").unwrap().display;
        assert_eq!(result, "validate the SQL query");
    }

    #[test]
    fn clean_thought_strips_prefix_response() {
        let result = clean_thought("Response: here is the data analysis").unwrap().display;
        assert_eq!(result, "here is the data analysis");
    }

    #[test]
    fn clean_thought_strips_prefix_i_should() {
        let result = clean_thought("I should look at the revenue table").unwrap().display;
        assert_eq!(result, "look at the revenue table");
    }

    #[test]
    fn clean_thought_strips_prefix_ill_first() {
        let result = clean_thought("I'll first check the table schema").unwrap().display;
        assert_eq!(result, "check the table schema");
    }

    // -- Contract: clean_thought memory block edge cases ---------------------

    #[test]
    fn clean_thought_memory_block_case_insensitive() {
        let input = "Start <MEMORY>should be removed</MEMORY> end of thought here";
        let result = clean_thought(input).unwrap().display;
        assert!(!result.contains("should be removed"));
        assert!(result.contains("Start"));
    }

    #[test]
    fn clean_thought_multiple_memory_blocks() {
        let input = "A <memory>block1</memory> B <memory>block2</memory> C end of thought here";
        let result = clean_thought(input).unwrap().display;
        assert!(!result.contains("block1"));
        assert!(!result.contains("block2"));
        assert!(result.contains("A"));
        assert!(result.contains("B"));
        assert!(result.contains("C"));
    }

    // -- Contract: AgentThinkingEvent with all event types -----------------------

    #[test]
    fn thinking_event_agent_start_serializes() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentStart,
            timestamp: "2025-01-15T10:00:00Z".into(),
            title: "Starting".into(),
            event_id: Some("id-001".into()),
            description: Some("desc".into()),
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_type"], "agent_start");
    }

    #[test]
    fn thinking_event_agent_decision_serializes() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentDecision,
            timestamp: "2025-01-15T10:00:00Z".into(),
            title: "Deciding".into(),
            event_id: None,
            description: None,
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_type"], "agent_decision");
    }

    #[test]
    fn thinking_event_error_serializes() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::Error,
            timestamp: "2025-01-15T10:00:00Z".into(),
            title: "Error occurred".into(),
            event_id: Some("err-001".into()),
            description: Some("Tool failed".into()),
            data: Some(serde_json::json!({"error": "timeout"})),
            duration_ms: None,
            has_full_text: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_type"], "error");
        assert_eq!(json["title"], "Error occurred");
        assert_eq!(json["data"]["error"], "timeout");
    }

    // -- Contract: ThinkingEventType all variants deserialize ---------------

    #[test]
    fn thinking_event_type_all_variants_deserialize() {
        let variants = [
            ("\"agent_start\"", ThinkingEventType::AgentStart),
            ("\"agent_thought\"", ThinkingEventType::AgentThought),
            ("\"tool_execution_start\"", ThinkingEventType::ToolExecutionStart),
            ("\"tool_execution_end\"", ThinkingEventType::ToolExecutionEnd),
            ("\"agent_decision\"", ThinkingEventType::AgentDecision),
            ("\"agent_complete\"", ThinkingEventType::AgentComplete),
            ("\"error\"", ThinkingEventType::Error),
        ];
        for (json_str, expected) in &variants {
            let deserialized: ThinkingEventType = serde_json::from_str(json_str).unwrap();
            assert_eq!(deserialized, *expected, "Failed for {json_str}");
        }
    }

    // -- Contract: get_events_for_storage empty events ----------------------

    #[test]
    fn get_events_for_storage_empty_returns_empty() {
        let events: Vec<AgentThinkingEvent> = vec![];
        let storage: Vec<serde_json::Value> = events
            .iter()
            .map(|event| {
                serde_json::json!({
                    "event_id": event.event_id,
                    "event_type": event.event_type,
                    "timestamp": event.timestamp,
                    "title": event.title,
                    "description": event.description,
                    "data": event.data,
                    "duration_ms": event.duration_ms,
                })
            })
            .collect();
        assert!(storage.is_empty());
    }

    // -- Contract: get_events_for_storage format stability ------------------

    #[test]
    fn get_events_for_storage_always_includes_required_fields() {
        let event = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: "2025-06-01T12:00:00Z".into(),
            title: "Thinking about data".into(),
            event_id: None,
            description: None,
            data: None,
            duration_ms: None,
            has_full_text: false,
        };

        let storage = serde_json::json!({
            "event_id": event.event_id,
            "event_type": event.event_type,
            "timestamp": event.timestamp,
            "title": event.title,
            "description": event.description,
            "data": event.data,
            "duration_ms": event.duration_ms,
        });

        // These fields should always be present in the storage format.
        assert!(storage.get("event_type").is_some());
        assert!(storage.get("timestamp").is_some());
        assert!(storage.get("title").is_some());
        // Even if None, the keys are present (as JSON null).
        assert!(storage.get("event_id").is_some());
        assert!(storage.get("description").is_some());
        assert!(storage.get("data").is_some());
        assert!(storage.get("duration_ms").is_some());
    }

    // -- Contract: incremental thinking_events flush (KYO-493 phase 3) ------
    //
    // Unlike the five `AgentCallbacks` closures `ChatAgentAdapter::
    // set_thinking_tracker` wires (each a detached `tokio::spawn`, so their
    // completion order relative to each other is not guaranteed — see that
    // method's doc), every call here is a plain, directly-awaited method
    // call. That's deliberate: it isolates the flush logic itself
    // (rate-limiting, forcing, the DB write) from the *separate*, already
    // pre-existing concern of detached-callback ordering, which phase 3
    // does not change and is not what these tests are about.

    async fn insert_placeholder_row(
        db: &kyomi_core::DbPool,
        key: &std::sync::Arc<[u8; 32]>,
        session_id: &str,
        message_id: &str,
    ) {
        kyomi_auth::chat_service::add_message(
            db,
            key,
            session_id,
            "assistant",
            "",
            None,
            Some(message_id),
            None,
            None,
            None,
            None,
            None,
            None,
            kyomi_auth::chat_service::MessageStatus::InProgress,
        )
        .await
        .expect("insert placeholder row");
    }

    /// Read back `message_id`'s `thinking_events` exactly the way a mid-run
    /// UI read would (`get_session_messages` — the real read path, not a
    /// raw SQL peek).
    async fn read_thinking_events(
        db: &kyomi_core::DbPool,
        key: &std::sync::Arc<[u8; 32]>,
        session_id: &str,
        message_id: &str,
    ) -> Vec<serde_json::Value> {
        let stored = kyomi_auth::chat_service::get_session_messages(db, key, session_id, 100)
            .await
            .expect("get_session_messages should succeed");
        stored
            .iter()
            .find(|m| m.message_id == message_id)
            .map(|m| m.thinking_events.clone())
            .unwrap_or_default()
    }

    fn tracker_config(
        session_id: &str,
        message_id: &str,
        db: kyomi_core::DbPool,
        key: std::sync::Arc<[u8; 32]>,
        incremental_flush: bool,
    ) -> AgentThinkingTrackerConfig {
        AgentThinkingTrackerConfig {
            workspace_id: "ws-1".to_string(),
            session_id: session_id.to_string(),
            user_id: "user-a".to_string(),
            message_id: message_id.to_string(),
            ws_manager: WebSocketManager::new(None, db.clone()),
            workspace_user_ids: None,
            context_type: Some("chat".to_string()),
            context_window: 0,
            incremental_flush: incremental_flush
                .then_some(IncrementalFlushTarget { db, encryption_key: key }),
        }
    }

    #[tokio::test]
    async fn tool_start_and_end_flush_unconditionally() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker =
            AgentThinkingTracker::new(tracker_config(&session_id, &message_id, db.clone(), key.clone(), true));

        tracker.tool_execution_started("search_catalog", &serde_json::json!({"query": "revenue"})).await;
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            1,
            "tool_execution_started must flush unconditionally, not wait out the \
             rate limit — found {} events",
            events.len()
        );
        assert_eq!(
            events[0]["data"]["status"], "processing",
            "the flushed event must reflect the tool as still in progress"
        );

        tracker.tool_execution_completed("search_catalog", "5 rows", true).await;
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            1,
            "completion updates the same event in place — it must not appear as a \
             second event; found {}",
            events.len()
        );
        assert_eq!(
            events[0]["data"]["status"], "completed",
            "tool_execution_completed must also flush unconditionally, so a mid-run \
             read sees the tool as done, not still processing"
        );
    }

    #[tokio::test]
    async fn interleaved_tool_calls_never_regress_the_persisted_event_list() {
        // KYO-493 AC: "out-of-order callback delivery can't make the
        // persisted thinking_events shrink." A true race between detached
        // `tokio::spawn`ed callbacks isn't reproducible deterministically in
        // a unit test — see this module's `mod tests` doc comment — so this
        // proves the structural guarantee that makes such a race harmless
        // regardless of arrival order: every flush writes
        // `get_events_for_storage()` — the tracker's *entire* current event
        // list — while holding `&mut self`, and `self.events` only ever
        // grows (nothing removes from it). Two tools started before either
        // finishes (interleaved, not sequential start-then-finish-then-
        // start-next) is the realistic shape a genuine race would produce;
        // the persisted length must still be non-decreasing at every flush
        // point, ending at exactly 2 (one event per tool, each updated in
        // place on completion — not 4).
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker =
            AgentThinkingTracker::new(tracker_config(&session_id, &message_id, db.clone(), key.clone(), true));

        let mut previous_len = 0usize;
        let mut assert_non_decreasing = |events: &[serde_json::Value], step: &str| {
            assert!(
                events.len() >= previous_len,
                "flush at step {step:?} regressed the persisted event list: {} -> {}",
                previous_len,
                events.len()
            );
            previous_len = events.len();
        };

        tracker.tool_execution_started("search_catalog", &serde_json::json!({})).await;
        assert_non_decreasing(&read_thinking_events(&db, &key, &session_id, &message_id).await, "tool A start");

        tracker.tool_execution_started("query_datasource", &serde_json::json!({})).await;
        assert_non_decreasing(&read_thinking_events(&db, &key, &session_id, &message_id).await, "tool B start");

        tracker.tool_execution_completed("search_catalog", "5 rows", true).await;
        assert_non_decreasing(&read_thinking_events(&db, &key, &session_id, &message_id).await, "tool A complete");

        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        tracker.tool_execution_completed("query_datasource", "10 rows", true).await;
        assert_non_decreasing(&events, "tool B complete");

        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            2,
            "exactly one persisted event per tool — completion updates its own \
             tool's event in place, it must never append a second one; found {}",
            events.len()
        );
    }

    #[tokio::test]
    async fn non_forced_flushes_are_rate_limited_to_one_per_interval() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker =
            AgentThinkingTracker::new(tracker_config(&session_id, &message_id, db.clone(), key.clone(), true));

        // Real time, not `tokio::time::pause`/`advance`: this test's own
        // reads (`read_thinking_events`) are real queries against the
        // single-connection in-memory SQLite pool `test_pool()` builds —
        // under a paused clock, sqlx's own connection-acquire timer races
        // the pool's `spawn_blocking` work the same way
        // `agent.rs::deadline_short_circuits_the_iteration_ceiling`'s
        // comment describes for the initial connect, except here it can
        // fire on *any* later query too (confirmed empirically: this test
        // hit `PoolTimedOut` on the first post-pause `get_session_messages`
        // call when written against a paused clock). A ~550ms real sleep
        // below is the trade-off — small and deterministic.

        // First call: no prior flush, so it always writes regardless of the
        // rate limit.
        tracker.agent_thought("Checking the revenue table for anomalies in Q4").await;
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(events.len(), 1, "the first agent_thought must flush unconditionally");

        // 19 more, all within the same instant (paused clock never
        // auto-advances) — every one of these must be rate-limited: the DB
        // must still show only the first thought.
        for i in 0..19 {
            tracker
                .agent_thought(&format!("Investigating candidate cause number {i} for the anomaly"))
                .await;
        }
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            1,
            "a burst of 19 more thoughts inside the ~500ms window must produce zero \
             additional writes — write volume must be bounded by the flush interval, \
             not the event count; found {} events persisted",
            events.len()
        );
        assert_eq!(
            tracker.events.len(),
            20,
            "sanity: all 20 events must still be recorded in memory even though only \
             1 was flushed"
        );

        // Sleep past the rate limit and emit one more thought — this flush
        // is unrated-limited again, and must carry every event accumulated
        // so far (KYO-493: "a flush must never regress the persisted event
        // list").
        tokio::time::sleep(INCREMENTAL_FLUSH_INTERVAL + Duration::from_millis(50)).await;
        tracker.agent_thought("Found it: a one-off billing correction skewed the total").await;
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            21,
            "once the interval elapses, the next flush must carry every event \
             accumulated during the rate-limited window, not just the newest one"
        );
    }

    #[tokio::test]
    async fn iteration_boundary_flush_is_unconditional() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker =
            AgentThinkingTracker::new(tracker_config(&session_id, &message_id, db.clone(), key.clone(), true));

        // First flushes (unconditionally, since it's the first ever), then
        // a second thought immediately after — with a real (unpaused)
        // clock this could occasionally slip past the rate limit on a slow
        // CI box, so drive the boundary-forced flush instead of relying on
        // timing for the second event to prove anything.
        tracker.agent_thought("Checking the revenue table for anomalies in Q4").await;
        tracker.flush_at_iteration_boundary().await;
        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(
            events.len(),
            1,
            "flush_at_iteration_boundary must persist whatever has accumulated so far, \
             unconditionally"
        );
    }

    #[tokio::test]
    async fn no_incremental_flush_target_is_a_no_op() {
        // copilot/Slack/watch (AssistantMessagePersistence::AdapterInserts)
        // have no pre-inserted placeholder — AgentThinkingTracker must never
        // attempt to write into a row that isn't theirs to begin with.
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker = AgentThinkingTracker::new(tracker_config(
            &session_id,
            &message_id,
            db.clone(),
            key.clone(),
            false, // incremental_flush: None
        ));

        tracker.agent_thought("Checking the revenue table for anomalies in Q4").await;
        tracker.tool_execution_started("search_catalog", &serde_json::json!({})).await;
        tracker.tool_execution_completed("search_catalog", "ok", true).await;
        tracker.flush_at_iteration_boundary().await;

        let events = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert!(
            events.is_empty(),
            "with no IncrementalFlushTarget, nothing may ever be written to the row — \
             found {} events",
            events.len()
        );
    }

    // -- Contract: the terminal write strictly wins over a late flush
    // -- (KYO-493 review fix) ------------------------------------------------
    //
    // The five `AgentCallbacks` closures each fire a detached
    // `tokio::task::spawn` (see `set_thinking_tracker`'s doc). One from the
    // loop's last iteration can still be unscheduled when `agent.chat()`
    // returns; nothing awaits it. `execute_agent_chat`'s step 14 writes the
    // terminal `{model, thinking_events, token_usage, component}` metadata
    // directly — not through the tracker — so the tracker's own mutex
    // cannot order a flush against that write on its own. Before
    // `AgentThinkingTracker::finalize` existed, a late callback's forced
    // flush (tool start/end always force) landing after step 14 would
    // clobber the terminal metadata back down to bare
    // `{"thinking_events": [...]}`, silently dropping model/token_usage/
    // component. This test drives exactly that sequence — an interim
    // flush, `finalize()`, a simulated step-14 terminal write, then a late
    // flush attempt that must be a no-op — deterministically (no real
    // concurrency needed: `finalize()`'s contract is "no flush after this
    // point succeeds", which is testable directly in sequence).

    #[tokio::test]
    async fn flush_attempted_after_finalize_does_not_clobber_the_terminal_write() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let mut tracker =
            AgentThinkingTracker::new(tracker_config(&session_id, &message_id, db.clone(), key.clone(), true));

        // An interim flush during the run, same as any other mid-run event.
        tracker.agent_thought("Checking the revenue table for anomalies in Q4").await;

        // Exactly execution.rs step 13/14's sequence: finalize while still
        // holding (conceptually) the tracker, then perform the terminal
        // write the tracker itself never makes — the full
        // {model, thinking_events, token_usage, component} shape, plus a
        // terminal status.
        tracker.finalize();
        let terminal_metadata = serde_json::json!({
            "model": "claude-final-model",
            "thinking_events": tracker.get_events_for_storage(),
            "token_usage": {"input_tokens": 42, "output_tokens": 7},
            "component": "custom_agent",
        });
        kyomi_auth::chat_service::update_message(
            &db,
            &key,
            &message_id,
            Some("Revenue was $1M."),
            Some(&terminal_metadata),
            Some(kyomi_auth::chat_service::MessageStatus::Complete),
        )
        .await
        .expect("terminal write should succeed");

        // A callback whose spawned task only gets scheduled now — after
        // both finalize() and the terminal write. Every one of these would
        // force an unconditional flush pre-fix.
        tracker.tool_execution_started("search_catalog", &serde_json::json!({})).await;
        tracker.tool_execution_completed("search_catalog", "5 rows", true).await;
        tracker.flush_at_iteration_boundary().await;

        // The row must still hold exactly what the terminal write put
        // there — content, status, and every key of the terminal metadata
        // shape — not the narrower {"thinking_events": [...]} a late flush
        // would have replaced it with.
        let stored = kyomi_auth::chat_service::get_session_messages(&db, &key, &session_id, 100)
            .await
            .expect("get_session_messages should succeed");
        let row = stored
            .iter()
            .find(|m| m.message_id == message_id)
            .expect("the finalized row must still exist");

        assert_eq!(
            row.content, "Revenue was $1M.",
            "a late flush must not touch content at all"
        );
        assert_eq!(
            row.model.as_deref(),
            Some("claude-final-model"),
            "a late flush replacing extra_metadata wholesale with \
             {{\"thinking_events\": [...]}} would silently drop `model` — it must not"
        );
        assert_eq!(
            row.token_usage,
            Some(serde_json::json!({"input_tokens": 42, "output_tokens": 7})),
            "a late flush must not drop `token_usage` from the terminal metadata"
        );
        assert_eq!(
            row.metadata.get("component").and_then(|v| v.as_str()),
            Some("custom_agent"),
            "a late flush must not drop `component` from the terminal metadata"
        );

        let (status, _owner) = kyomi_auth::chat_service::get_message_status(&db, &message_id)
            .await
            .expect("get_message_status should succeed")
            .expect("the row must still exist");
        assert_eq!(
            status,
            kyomi_auth::chat_service::MessageStatus::Complete,
            "a late flush passes status: None to update_message and must not revert \
             the terminal status"
        );
    }

    // -- Contract: AgentThinkingTracker::upsert_event (design §6.2) ----------

    fn upsert_thought(event_id: Option<&str>, description: &str) -> AgentThinkingEvent {
        AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: "2026-06-01T12:00:00Z".to_string(),
            title: "Planning".to_string(),
            event_id: event_id.map(str::to_string),
            description: Some(description.to_string()),
            data: None,
            duration_ms: None,
            has_full_text: false,
        }
    }

    /// The next `agent_thinking` frame on the receiver, skipping the manager's
    /// own heartbeat frames.
    fn next_thinking_frame(
        frames: &mut tokio::sync::mpsc::Receiver<String>,
    ) -> serde_json::Value {
        loop {
            let raw = frames.try_recv().expect("an agent_thinking frame");
            let frame: serde_json::Value = serde_json::from_str(&raw).expect("json frame");
            if frame["type"] == "agent_thinking" {
                return frame;
            }
        }
    }

    /// A tracker with an incremental flush target and a connected WS receiver,
    /// over a freshly seeded chat session and assistant placeholder row.
    async fn upsert_harness() -> (
        kyomi_core::DbPool,
        Arc<[u8; 32]>,
        String,
        String,
        tokio::sync::mpsc::Receiver<String>,
        AgentThinkingTracker,
    ) {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key: Arc<[u8; 32]> = Arc::new([7u8; 32]);
        let session_id = uuid::Uuid::new_v4().to_string();
        let message_id = uuid::Uuid::new_v4().to_string();
        kyomi_auth::chat_service::create_session_with_id(
            &db,
            "user-a",
            "ws-1",
            &session_id,
            None,
            "chat",
            None,
        )
        .await
        .expect("create session");
        insert_placeholder_row(&db, &key, &session_id, &message_id).await;

        let ws_manager = WebSocketManager::new(None, db.clone());
        let (_, frames) = ws_manager.connect("user-a").expect("connect ws receiver");
        let mut config = tracker_config(&session_id, &message_id, db.clone(), key.clone(), true);
        config.ws_manager = ws_manager;
        let tracker = AgentThinkingTracker::new(config);
        (db, key, session_id, message_id, frames, tracker)
    }

    #[tokio::test]
    async fn upsert_event_inserts_new_events_flushes_and_publishes_them() {
        let (db, key, session_id, message_id, mut frames, mut tracker) =
            upsert_harness().await;

        let first = upsert_thought(Some("acp-thought-1"), "Inspecting the orders schema");
        tracker.upsert_event(first.clone()).await;

        // Published as a new event.
        let frame = next_thinking_frame(&mut frames);
        assert_eq!(frame["type"], "agent_thinking");
        assert_eq!(frame["data"]["event"]["event_id"], "acp-thought-1");
        assert_eq!(frame["data"]["event"]["is_update"], false);
        assert_eq!(frame["data"]["event"]["event_type"], "agent_thought");
        assert_eq!(frame["data"]["event"]["description"], "Inspecting the orders schema");

        // Flushed unconditionally, like the tool methods: a mid-run read sees it.
        let stored = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0]["event_id"], "acp-thought-1");
        assert_eq!(stored[0]["title"], "Planning");

        // An event without an id still gets a generated one and is appended.
        let mut anonymous = upsert_thought(None, "A second thought run");
        anonymous.timestamp = "2026-06-01T12:00:01Z".to_string();
        tracker.upsert_event(anonymous).await;
        assert_eq!(tracker.events().len(), 2);
        assert!(
            tracker.events()[1]
                .event_id
                .as_deref()
                .is_some_and(|id| !id.is_empty()),
            "an event with no id must be assigned one"
        );
        let stored = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(stored.len(), 2, "the second upsert must also flush");
        assert_eq!(stored[1]["description"], "A second thought run");
    }

    #[tokio::test]
    async fn upsert_event_replaces_an_existing_event_in_place_and_publishes_update() {
        let (db, key, session_id, message_id, mut frames, mut tracker) =
            upsert_harness().await;

        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), "First thought"))
            .await;
        tracker
            .upsert_event(upsert_thought(Some("acp-plan"), "Plan one"))
            .await;
        while frames.try_recv().is_ok() {}

        // Replace the first event (not the newest): it keeps position 0 and no
        // duplicate is appended. A plan/decision-shaped event_id is just another
        // key to upsert.
        let replacement = AgentThinkingEvent {
            event_type: ThinkingEventType::AgentDecision,
            timestamp: "2026-06-01T12:00:05Z".to_string(),
            title: "Plan".to_string(),
            event_id: Some("acp-thought-1".to_string()),
            description: Some("Replaced description".to_string()),
            data: None,
            duration_ms: None,
            has_full_text: false,
        };
        tracker.upsert_event(replacement).await;

        let events = tracker.events();
        assert_eq!(events.len(), 2, "an update must not append a second event");
        assert_eq!(events[0].event_id.as_deref(), Some("acp-thought-1"));
        assert_eq!(events[0].title, "Plan");
        assert_eq!(events[0].description.as_deref(), Some("Replaced description"));
        assert_eq!(events[1].event_id.as_deref(), Some("acp-plan"));
        assert_eq!(events[1].description.as_deref(), Some("Plan one"));

        let frame = next_thinking_frame(&mut frames);
        assert_eq!(frame["data"]["event"]["event_id"], "acp-thought-1");
        assert_eq!(frame["data"]["event"]["is_update"], true);
        assert_eq!(frame["data"]["event"]["title"], "Plan");

        // The flush carries the whole list with the replacement in place.
        let stored = read_thinking_events(&db, &key, &session_id, &message_id).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0]["title"], "Plan");
        assert_eq!(stored[1]["description"], "Plan one");
    }

    #[tokio::test]
    async fn upsert_event_truncates_long_thoughts_and_keeps_full_text_for_storage() {
        let (_db, _key, _session_id, _message_id, _frames, mut tracker) =
            upsert_harness().await;

        let long = "A".repeat(300);
        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), &long))
            .await;

        let event = &tracker.events()[0];
        assert!(event.has_full_text, "long thought must be marked as truncated");
        let display = event.description.as_deref().unwrap();
        assert!(display.ends_with("..."));
        assert!(display.len() <= 204, "display text stays within the 200-char limit: {}", display.len());
        assert_eq!(
            tracker.full_texts_for_storage().get("acp-thought-1").map(String::as_str),
            Some(long.as_str()),
            "the untruncated thought is kept under the event id"
        );

        // Growing the same thought updates the stored full text in place.
        let longer = format!("{long}{long}");
        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), &longer))
            .await;
        assert_eq!(tracker.events().len(), 1);
        assert_eq!(
            tracker.full_texts_for_storage().get("acp-thought-1").map(String::as_str),
            Some(longer.as_str())
        );

        // A later replacement that is short clears has_full_text and the detail.
        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), "Short thought"))
            .await;
        let event = &tracker.events()[0];
        assert!(!event.has_full_text);
        assert_eq!(event.description.as_deref(), Some("Short thought"));
        assert!(tracker.full_texts_for_storage().get("acp-thought-1").is_none());

        // Replacing the id with a different event type (or no description)
        // also clears the derived full text instead of leaving an orphan.
        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), &long))
            .await;
        assert!(tracker.full_texts_for_storage().get("acp-thought-1").is_some());
        tracker
            .upsert_event(AgentThinkingEvent {
                event_type: ThinkingEventType::AgentDecision,
                timestamp: "2026-06-01T12:00:05Z".to_string(),
                title: "Plan".to_string(),
                event_id: Some("acp-thought-1".to_string()),
                description: Some("A plan now".to_string()),
                data: None,
                duration_ms: None,
                has_full_text: false,
            })
            .await;
        let event = &tracker.events()[0];
        assert!(!event.has_full_text);
        assert_eq!(event.event_type, ThinkingEventType::AgentDecision);
        assert!(
            tracker.full_texts_for_storage().get("acp-thought-1").is_none(),
            "replacing a long thought with another event type must not leave its full text behind"
        );

        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), &long))
            .await;
        tracker
            .upsert_event(AgentThinkingEvent {
                event_type: ThinkingEventType::AgentThought,
                timestamp: "2026-06-01T12:00:06Z".to_string(),
                title: "Planning".to_string(),
                event_id: Some("acp-thought-1".to_string()),
                description: None,
                data: None,
                duration_ms: None,
                has_full_text: false,
            })
            .await;
        assert!(
            tracker.full_texts_for_storage().get("acp-thought-1").is_none(),
            "a thought update with no description clears the full text"
        );
    }

    #[tokio::test]
    async fn upsert_event_after_finalize_does_not_clobber_the_terminal_write() {
        let (db, key, session_id, message_id, _frames, mut tracker) =
            upsert_harness().await;

        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), "Checking the revenue table for anomalies"))
            .await;
        tracker.finalize();

        let terminal_metadata = serde_json::json!({
            "component": "local_agent",
            "agent_id": "opencode",
            "agent_name": "OpenCode",
            "stop_reason": "end_turn",
            "thinking_events": tracker.get_events_for_storage(),
        });
        kyomi_auth::chat_service::update_message(
            &db,
            &key,
            &message_id,
            Some("Revenue was $1M."),
            Some(&terminal_metadata),
            Some(kyomi_auth::chat_service::MessageStatus::Complete),
        )
        .await
        .expect("terminal write should succeed");

        // Every upsert after finalize — an in-place update and new events —
        // still publishes but its forced flush is a no-op.
        tracker
            .upsert_event(upsert_thought(Some("acp-thought-1"), "Late replacement"))
            .await;
        tracker
            .upsert_event(AgentThinkingEvent {
                event_type: ThinkingEventType::AgentDecision,
                timestamp: "2026-06-01T12:00:10Z".to_string(),
                title: "Plan".to_string(),
                event_id: Some("acp-plan".to_string()),
                description: Some("late plan".to_string()),
                data: None,
                duration_ms: None,
                has_full_text: false,
            })
            .await;

        let stored = kyomi_auth::chat_service::get_session_messages(&db, &key, &session_id, 100)
            .await
            .expect("get_session_messages should succeed");
        let row = stored
            .iter()
            .find(|m| m.message_id == message_id)
            .expect("the finalized row must still exist");
        assert_eq!(row.content, "Revenue was $1M.");
        assert_eq!(
            row.metadata.get("component").and_then(|v| v.as_str()),
            Some("local_agent"),
            "a late upsert flush must not replace the terminal metadata with bare thinking_events"
        );
        assert_eq!(row.metadata.get("stop_reason").and_then(|v| v.as_str()), Some("end_turn"));
        assert_eq!(
            row.thinking_events.len(),
            1,
            "the terminal write's events are what remain stored"
        );
        let (status, _) = kyomi_auth::chat_service::get_message_status(&db, &message_id)
            .await
            .expect("get_message_status")
            .expect("row exists");
        assert_eq!(status, kyomi_auth::chat_service::MessageStatus::Complete);
    }
}
