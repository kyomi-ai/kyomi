// SPDX-License-Identifier: AGPL-3.0-or-later

//! Map ACP `session/update` notifications onto Kyomi chat effects (design §6.2).
//!
//! [`AcpMapper`] is pure: no I/O, database access, WebSocket sends or
//! background tasks. It accumulates the turn's response buffer and returns
//! the [`Effect`]s an effects runner must apply, in order. The local-agent
//! host (S5b) executes them: [`Effect::StreamText`] becomes
//! `send_chat_stream`, [`Effect::UpsertThinking`] goes to
//! `AgentThinkingTracker::upsert_event`, [`Effect::ThoughtComplete`] stores that
//! thought's full text, and [`Effect::SetTitleIfUntitled`]
//! sets the chat's title only when it has none yet.
//!
//! One [`AcpMapper`] covers one turn's update stream. The final assistant
//! message is [`AcpMapper::response`].

use std::collections::HashMap;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, Diff, Plan, PlanEntryStatus, SessionUpdate, ToolCall,
    ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolKind,
};
use kyomi_agent::thinking::{
    AgentThinkingEvent, TOOL_FRIENDLY_NAMES, ThinkingEventType, format_tool_schema,
};
use kyomi_types::tool_names::{kyomi_labels_in_code, tool_label};
use serde_json::{Value, json};
use tracing::debug;

/// One thing the chat turn has to do in response to an ACP update.
#[derive(Debug, Clone)]
pub enum Effect {
    /// Append `content` to the assistant response at byte offset
    /// `content_offset` and stream it (`send_chat_stream` / `chat_stream`).
    StreamText {
        content: String,
        content_offset: usize,
    },
    /// Insert or update a thinking-timeline event, keyed by its `event_id`.
    UpsertThinking(AgentThinkingEvent),
    /// The thought run under `event_id` has ended: no more text will join it.
    ThoughtComplete { event_id: String },
    /// Set the chat's title if it has none yet (`session_info_update`).
    SetTitleIfUntitled { title: String },
}

/// Maps one turn's ACP session updates to Kyomi chat effects (design §6.2).
#[derive(Debug)]
pub struct AcpMapper {
    /// The assistant message built from the turn's text chunks and notes.
    response: String,
    /// A tool call happened since the last message text segment: the next
    /// segment is prefixed with a blank-line separator.
    tool_since_text: bool,
    /// Number of thought runs started so far (`acp-thought-<n>` ids).
    thought_runs: u32,
    /// The currently open contiguous thought run.
    active_thought: Option<u32>,
    /// Text accumulated for the currently open thought run.
    thought_text: String,
    /// Timestamp of the first chunk of the currently open thought run.
    thought_timestamp: String,
    /// Tool calls seen this turn, keyed by ACP `toolCallId`.
    tools: HashMap<String, ToolCallState>,
    /// First timestamp of the turn's plan, kept stable while it is replaced.
    plan_timestamp: Option<String>,
}

impl Default for AcpMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpMapper {
    pub fn new() -> Self {
        Self {
            response: String::new(),
            tool_since_text: false,
            thought_runs: 0,
            active_thought: None,
            thought_text: String::new(),
            thought_timestamp: String::new(),
            tools: HashMap::new(),
            plan_timestamp: None,
        }
    }

    /// The assistant message accumulated so far (the final buffer when the
    /// turn ends).
    pub fn response(&self) -> &str {
        &self.response
    }

    /// Consume the mapper and return the final assistant message.
    pub fn into_response(self) -> String {
        self.response
    }

    /// Map one `session/update` to the Kyomi effects it produces.
    ///
    /// Ignored updates produce no effects and are logged at `debug` with the
    /// variant name only — never their content.
    pub fn map(&mut self, update: &SessionUpdate) -> Vec<Effect> {
        let mut completed = None;
        if matches!(
            update,
            SessionUpdate::AgentMessageChunk(_)
                | SessionUpdate::ToolCall(_)
                | SessionUpdate::ToolCallUpdate(_)
                | SessionUpdate::Plan(_)
        ) {
            // Contiguous thoughts share one event; the answer or another step
            // closes the run. Bookkeeping updates arrive in the middle of one.
            completed = self.active_thought.take();
            self.thought_text.clear();
        }
        let mut effects = self.map_update(update);
        if let Some(run) = completed {
            let event_id = thought_event_id(run);
            effects.insert(0, Effect::ThoughtComplete { event_id });
        }
        effects
    }

    fn map_update(&mut self, update: &SessionUpdate) -> Vec<Effect> {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => self.message_chunk(chunk),
            SessionUpdate::AgentThoughtChunk(chunk) => self.thought_chunk(chunk),
            SessionUpdate::ToolCall(call) => self.tool_call(call),
            SessionUpdate::ToolCallUpdate(update) => self.tool_call_update(update),
            SessionUpdate::Plan(plan) => self.plan(plan),
            SessionUpdate::SessionInfoUpdate(info) => {
                if let MaybeUndefined::Value(title) = &info.title {
                    let title = title.trim();
                    if !title.is_empty() {
                        return vec![Effect::SetTitleIfUntitled {
                            title: title.to_string(),
                        }];
                    }
                }
                debug!(update = "session_info_update", "ignoring ACP session update without a title");
                Vec::new()
            }
            other => {
                debug!(
                    update = session_update_name(other),
                    "ignoring ACP session update"
                );
                Vec::new()
            }
        }
    }

    /// Append one message-text segment (text chunk or non-text note) to the
    /// response buffer, inserting the separator after an intervening tool
    /// call.
    fn append_response(&mut self, text: &str) -> Option<Effect> {
        if text.is_empty() {
            return None;
        }
        let separator = self.tool_since_text && !self.response.is_empty();
        let content_offset = self.response.len();
        let mut content = String::with_capacity(
            text.len() + if separator { "\n\n".len() } else { 0 },
        );
        if separator {
            content.push_str("\n\n");
        }
        content.push_str(text);
        self.response.push_str(&content);
        self.tool_since_text = false;
        Some(Effect::StreamText {
            content,
            content_offset,
        })
    }

    fn message_chunk(&mut self, chunk: &ContentChunk) -> Vec<Effect> {
        let text = match &chunk.content {
            ContentBlock::Text(text) => text.text.as_str(),
            ContentBlock::Image(_) => {
                "*(The agent sent an image, which Kyomi's chat doesn't display.)*"
            }
            ContentBlock::Audio(_) => {
                "*(The agent sent audio, which Kyomi's chat doesn't display.)*"
            }
            ContentBlock::Resource(_) => {
                "*(The agent sent an embedded resource, which Kyomi's chat doesn't display.)*"
            }
            ContentBlock::ResourceLink(_) => {
                "*(The agent sent a resource link, which Kyomi's chat doesn't display.)*"
            }
            other => {
                debug!(
                    block = content_block_name(other),
                    "ignoring unsupported agent_message_chunk content"
                );
                return Vec::new();
            }
        };
        self.append_response(text).into_iter().collect()
    }

    fn thought_chunk(&mut self, chunk: &ContentChunk) -> Vec<Effect> {
        let ContentBlock::Text(text) = &chunk.content else {
            debug!(
                block = content_block_name(&chunk.content),
                "ignoring non-text agent_thought_chunk content"
            );
            return Vec::new();
        };
        if text.text.is_empty() {
            return Vec::new();
        }
        let run = match self.active_thought {
            Some(run) => run,
            None => {
                self.thought_runs += 1;
                let run = self.thought_runs;
                self.active_thought = Some(run);
                self.thought_text.clear();
                self.thought_timestamp = now();
                run
            }
        };
        self.thought_text.push_str(&text.text);
        vec![Effect::UpsertThinking(AgentThinkingEvent {
            event_type: ThinkingEventType::AgentThought,
            timestamp: self.thought_timestamp.clone(),
            title: "Planning".to_string(),
            event_id: Some(thought_event_id(run)),
            description: Some(self.thought_text.clone()),
            data: None,
            duration_ms: None,
            has_full_text: false,
        })]
    }

    fn tool_call(&mut self, call: &ToolCall) -> Vec<Effect> {
        let id = call.tool_call_id.0.to_string();
        self.tool_since_text = true;
        let event = if let Some(existing) = self.tools.get_mut(&id) {
            // A duplicate or out-of-order `tool_call` for an id already seen
            // must not regress its state. While the call is still processing,
            // the newer title/name/kind/input may fill in or replace fields
            // (output and first-sight time are kept); once a terminal outcome
            // exists, keep it and re-emit the current event unchanged.
            if existing.outcome.is_none() {
                existing.acp_title = call.title.clone();
                if call.name.is_some() {
                    existing.name = call.name.clone();
                }
                if call.kind != ToolKind::default() {
                    existing.kind = call.kind;
                }
                if call.raw_input.is_some() {
                    existing.raw_input = call.raw_input.clone();
                }
            }
            existing.to_event()
        } else {
            let state = ToolCallState {
                tool_call_id: id.clone(),
                acp_title: call.title.clone(),
                name: call.name.clone(),
                kind: call.kind,
                raw_input: call.raw_input.clone(),
                output: None,
                outcome: None,
                first_seen: tokio::time::Instant::now(),
                timestamp: now(),
            };
            let event = state.to_event();
            self.tools.insert(id, state);
            event
        };
        vec![Effect::UpsertThinking(event)]
    }

    fn tool_call_update(&mut self, update: &ToolCallUpdate) -> Vec<Effect> {
        let id = update.tool_call_id.0.to_string();
        let fields = &update.fields;
        let state = self.tools.entry(id.clone()).or_insert_with(|| ToolCallState {
            tool_call_id: id,
            acp_title: fields
                .title
                .clone()
                .or_else(|| fields.name.clone())
                .unwrap_or_else(|| "Tool call".to_string()),
            name: fields.name.clone(),
            kind: fields.kind.unwrap_or_default(),
            raw_input: fields.raw_input.clone(),
            output: None,
            outcome: None,
            first_seen: tokio::time::Instant::now(),
            timestamp: now(),
        });

        if let Some(title) = &fields.title {
            state.acp_title = title.clone();
        }
        if let Some(name) = &fields.name {
            state.name = Some(name.clone());
        }
        if let Some(kind) = fields.kind {
            state.kind = kind;
        }
        if let Some(raw_input) = &fields.raw_input {
            state.raw_input = Some(raw_input.clone());
        }
        if let Some(content) = &fields.content {
            // `content` replaces the collection: an empty or unsupported
            // replacement clears any earlier output instead of leaving stale
            // text behind.
            state.output = tool_output(content);
        }
        if let Some(status) = fields.status {
            match status {
                ToolCallStatus::Completed | ToolCallStatus::Failed => {
                    let duration_ms = state
                        .outcome
                        .map(|outcome| outcome.duration_ms)
                        .unwrap_or_else(|| state.first_seen.elapsed().as_millis() as u64);
                    state.outcome = Some(ToolOutcome {
                        success: matches!(status, ToolCallStatus::Completed),
                        duration_ms,
                    });
                }
                // `pending` and `in_progress` keep the event processing.
                _ => {}
            }
        }

        let event = state.to_event();
        self.tool_since_text = true;
        vec![Effect::UpsertThinking(event)]
    }

    fn plan(&mut self, plan: &Plan) -> Vec<Effect> {
        let description = plan
            .entries
            .iter()
            .map(|entry| {
                let mark = match entry.status {
                    PlanEntryStatus::Pending => "☐",
                    PlanEntryStatus::InProgress => "◐",
                    PlanEntryStatus::Completed => "☑",
                    // `PlanEntryStatus` is non-exhaustive; an unknown future
                    // status is shown as pending rather than dropped.
                    _ => "☐",
                };
                format!("{mark} {}", entry.content)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let timestamp = self
            .plan_timestamp
            .get_or_insert_with(now)
            .clone();
        vec![Effect::UpsertThinking(AgentThinkingEvent {
            event_type: ThinkingEventType::AgentDecision,
            timestamp,
            title: "Plan".to_string(),
            event_id: Some("acp-plan".to_string()),
            description: Some(description),
            data: None,
            duration_ms: None,
            has_full_text: false,
        })]
    }
}

/// A tool call's state across its `tool_call` and `tool_call_update` updates.
#[derive(Debug)]
struct ToolCallState {
    tool_call_id: String,
    /// The agent's human-readable title, replaced by `title` updates.
    acp_title: String,
    /// The agent's programmatic tool name, replaced by `name` updates.
    name: Option<String>,
    kind: ToolKind,
    raw_input: Option<Value>,
    /// Parsed/assembled output content from `tool_call_update.content`.
    output: Option<Value>,
    /// Set once a terminal (`completed` / `failed`) update arrives.
    outcome: Option<ToolOutcome>,
    first_seen: tokio::time::Instant,
    /// First-seen timestamp, kept stable across in-place updates.
    timestamp: String,
}

#[derive(Debug, Clone, Copy)]
struct ToolOutcome {
    success: bool,
    duration_ms: u64,
}

impl ToolCallState {
    /// The Kyomi tool this call names, when its `name` or `title` is one after
    /// stripping the agent's `kyomi` MCP server prefix.
    fn kyomi_tool(&self) -> Option<&'static str> {
        known_kyomi_tool(self.name.as_deref())
            .or_else(|| known_kyomi_tool(Some(&self.acp_title)))
    }

    /// The tool name used in `data.tool_name` and `schema.tool`.
    fn tool_name(&self) -> String {
        if let Some(kyomi) = self.kyomi_tool() {
            return kyomi.to_string();
        }
        self.name
            .clone()
            .unwrap_or_else(|| self.acp_title.clone())
    }

    /// The labels of the Kyomi calls in a code-mode tool call. OpenCode's
    /// `execute` tool runs a small program whose `tools.kyomi.<tool>(...)`
    /// calls are the real Kyomi tools (design §6.2).
    fn execute_kyomi_labels(&self) -> Vec<String> {
        let is_execute = self.name.as_deref() == Some("execute")
            || self.acp_title.eq_ignore_ascii_case("execute");
        if !is_execute {
            return Vec::new();
        }
        self.raw_input
            .as_ref()
            .and_then(|input| input.get("code"))
            .and_then(Value::as_str)
            .map(kyomi_labels_in_code)
            .unwrap_or_default()
    }

    /// The title without its completion mark: Kyomi's label for a Kyomi tool,
    /// the agent's title for any other tool. A code-mode call that invokes
    /// Kyomi tools is titled by those calls instead of the generic `execute`
    /// wrapper.
    fn base_title(&self) -> String {
        if let Some(kyomi) = self.kyomi_tool() {
            return tool_label(kyomi, self.raw_input.as_ref().unwrap_or(&Value::Null));
        }
        let labels = self.execute_kyomi_labels();
        if labels.is_empty() {
            self.acp_title.clone()
        } else {
            labels.join(" + ")
        }
    }

    fn title(&self) -> String {
        let base = self.base_title();
        match self.outcome {
            Some(outcome) if outcome.success => format!("\u{2705} {base}"),
            Some(_) => format!("\u{274c} {base}"),
            None => base,
        }
    }

    fn description(&self) -> String {
        match self.outcome {
            Some(outcome) if outcome.success => format!("Done! ({}ms)", outcome.duration_ms),
            Some(outcome) => format!("Failed ({}ms)", outcome.duration_ms),
            None => "Working on it...".to_string(),
        }
    }

    fn schema(&self) -> Value {
        let tool_name = self.tool_name();
        let input = self.raw_input.clone().unwrap_or(Value::Null);
        let mut schema = format_tool_schema(&tool_name, &input, true);
        if let Some(output) = &self.output {
            let output_schema = format_tool_schema(&tool_name, output, false);
            if let (Some(schema_obj), Some(output_obj)) =
                (schema.as_object_mut(), output_schema.as_object())
            {
                for (key, value) in output_obj {
                    schema_obj.insert(key.clone(), value.clone());
                }
            }
        }
        schema
    }

    fn to_event(&self) -> AgentThinkingEvent {
        let mut data = json!({
            "tool_name": self.tool_name(),
            "tool_call_id": self.tool_call_id.as_str(),
            "kind": tool_kind_name(self.kind),
            "status": "processing",
            "schema": self.schema(),
        });
        if let Some(outcome) = self.outcome {
            data["status"] = Value::String("completed".to_string());
            data["success"] = Value::Bool(outcome.success);
        }
        AgentThinkingEvent {
            event_type: ThinkingEventType::ToolExecutionStart,
            timestamp: self.timestamp.clone(),
            title: self.title(),
            event_id: Some(format!("acp-tool-{}", self.tool_call_id)),
            description: Some(self.description()),
            data: Some(data),
            duration_ms: self.outcome.map(|outcome| outcome.duration_ms),
            has_full_text: false,
        }
    }
}

/// A Kyomi MCP tool name recognized after stripping the agent's server prefix:
/// `mcp__kyomi__`, `kyomi_` or `kyomi/`. Returns the known tool name.
fn known_kyomi_tool(candidate: Option<&str>) -> Option<&'static str> {
    let candidate = candidate?;
    let stripped = ["mcp__kyomi__", "kyomi_", "kyomi/"]
        .into_iter()
        .find_map(|prefix| candidate.strip_prefix(prefix))?;
    TOOL_FRIENDLY_NAMES
        .iter()
        .find(|(name, _)| *name == stripped)
        .map(|(name, _)| *name)
}

/// Assemble `tool_call_update.content` into the schema's `output` value.
///
/// Text blocks are joined and, when they form a JSON payload (Kyomi's own MCP
/// tools return JSON text), parsed into JSON so Kyomi's tool renderers get the
/// same shape they get in a native chat. Diffs are rendered as their path plus
/// unified diff text. Terminal and session references are not displayed.
fn tool_output(content: &[ToolCallContent]) -> Option<Value> {
    let mut parts: Vec<String> = Vec::new();
    let mut had_diff = false;
    for item in content {
        match item {
            ToolCallContent::Content(content) => match &content.content {
                ContentBlock::Text(text) => {
                    if !text.text.is_empty() {
                        parts.push(text.text.clone());
                    }
                }
                other => {
                    debug!(
                        block = content_block_name(other),
                        "ignoring non-text tool call content"
                    );
                }
            },
            ToolCallContent::Diff(diff) => {
                parts.push(render_diff(diff));
                had_diff = true;
            }
            ToolCallContent::Terminal(_) => {
                debug!(content = "terminal", "ignoring unsupported tool call content");
            }
            ToolCallContent::Session(_) => {
                debug!(content = "session", "ignoring unsupported tool call content");
            }
            _ => {
                debug!(content = "unknown", "ignoring unsupported tool call content");
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("\n");
    if !had_diff && let Ok(parsed) = serde_json::from_str::<Value>(&joined) {
        return Some(parsed);
    }
    Some(Value::String(joined))
}

/// Render an ACP `Diff` as its path plus unified diff text.
///
/// A full replacement hunk: every old line is removed and every new line added,
/// with the file path in the unified `---`/`+++` headers.
fn render_diff(diff: &Diff) -> String {
    let path = diff.path.display();
    let old_lines = diff_lines(diff.old_text.as_deref().unwrap_or(""));
    let new_lines = diff_lines(&diff.new_text);
    let mut out = String::new();
    if diff.old_text.is_some() {
        out.push_str(&format!("--- a/{path}\n"));
    } else {
        out.push_str("--- /dev/null\n");
    }
    out.push_str(&format!("+++ b/{path}\n"));
    if old_lines.is_empty() && new_lines.is_empty() {
        out.push_str("@@ -0,0 +0,0 @@\n");
        return out;
    }
    out.push_str(&format!(
        "@@ -{} +{} @@\n",
        hunk_range(old_lines.len()),
        hunk_range(new_lines.len())
    ));
    for line in old_lines {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new_lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n').unwrap_or(text).split('\n').collect()
}

fn hunk_range(count: usize) -> String {
    if count == 0 {
        "0,0".to_string()
    } else {
        format!("1,{count}")
    }
}

/// The ACP wire name of a `ToolKind`.
pub(crate) fn tool_kind_name(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch_mode",
        ToolKind::Other => "other",
        _ => "other",
    }
}

/// The ACP wire name of a `ContentBlock`, for debug logs (never its content).
fn content_block_name(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text(_) => "text",
        ContentBlock::Image(_) => "image",
        ContentBlock::Audio(_) => "audio",
        ContentBlock::Resource(_) => "resource",
        ContentBlock::ResourceLink(_) => "resource_link",
        _ => "unknown",
    }
}

/// The ACP wire name of a `SessionUpdate`, for debug logs (never its content).
///
/// A variant added by a newer, non-exhaustive schema logs `unknown` rather
/// than its `Debug` form, because `Debug` would include the update's payload
/// and the logging rule keeps content out of protocol debug logs.
fn session_update_name(update: &SessionUpdate) -> &'static str {
    match update {
        SessionUpdate::UserMessageChunk(_) => "user_message_chunk",
        SessionUpdate::AgentMessageChunk(_) => "agent_message_chunk",
        SessionUpdate::AgentThoughtChunk(_) => "agent_thought_chunk",
        SessionUpdate::ToolCall(_) => "tool_call",
        SessionUpdate::ToolCallUpdate(_) => "tool_call_update",
        SessionUpdate::Plan(_) => "plan",
        SessionUpdate::PlanUpdate(_) => "plan_update",
        SessionUpdate::PlanRemoved(_) => "plan_removed",
        SessionUpdate::AvailableCommandsUpdate(_) => "available_commands_update",
        SessionUpdate::CurrentModeUpdate(_) => "current_mode_update",
        SessionUpdate::ConfigOptionUpdate(_) => "config_option_update",
        SessionUpdate::SessionInfoUpdate(_) => "session_info_update",
        SessionUpdate::UsageUpdate(_) => "usage_update",
        SessionUpdate::Notice(_) => "notice",
        SessionUpdate::CompactionUpdate(_) => "compaction_update",
        SessionUpdate::CompactionSummaryChunk(_) => "compaction_summary_chunk",
        SessionUpdate::SubagentUpdate(_) => "subagent_update",
        SessionUpdate::SessionMessage(_) => "session_message",
        SessionUpdate::SessionMessageChunk(_) => "session_message_chunk",
        _ => "unknown",
    }
}

fn thought_event_id(run: u32) -> String {
    format!("acp-thought-{run}")
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_test_tracing::capture_tracing;
    use serde_json::json;
    use tracing::Level;

    fn update(value: Value) -> SessionUpdate {
        serde_json::from_value(value).expect("valid ACP session update fixture")
    }

    fn thinking(effects: &[Effect]) -> Vec<&AgentThinkingEvent> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::UpsertThinking(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn streamed(effects: &[Effect]) -> Vec<(&str, usize)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::StreamText {
                    content,
                    content_offset,
                } => Some((content.as_str(), *content_offset)),
                _ => None,
            })
            .collect()
    }

    // -- agent_message_chunk ------------------------------------------------

    #[test]
    fn text_chunks_append_to_the_response_and_stream_at_byte_offsets() {
        let mut mapper = AcpMapper::new();
        let first = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Revenue grew "}
        })));
        assert_eq!(streamed(&first), vec![("Revenue grew ", 0)]);
        assert_eq!(mapper.response(), "Revenue grew ");

        let second = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "12% year over year."}
        })));
        assert_eq!(streamed(&second), vec![("12% year over year.", 13)]);
        assert_eq!(mapper.response(), "Revenue grew 12% year over year.");
        assert_eq!(mapper.into_response(), "Revenue grew 12% year over year.");
    }

    #[test]
    fn a_tool_call_between_message_segments_inserts_a_blank_line_separator() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Let me check."}
        })));
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Run SQL",
            "rawInput": {"sql": "select 1"}
        })));
        let after_tool = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "The answer is 1."}
        })));
        assert_eq!(
            streamed(&after_tool),
            vec![("\n\nThe answer is 1.", "Let me check.".len())]
        );
        assert_eq!(mapper.response(), "Let me check.\n\nThe answer is 1.");

        // Consecutive text after the separator needs no further separator.
        let more = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": " Done."}
        })));
        assert_eq!(streamed(&more), vec![(" Done.", mapper.response().len() - " Done.".len())]);
    }

    #[test]
    fn a_tool_call_before_any_text_does_not_lead_the_first_segment_with_a_separator() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Run SQL"
        })));
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Done."}
        })));
        assert_eq!(streamed(&effects), vec![("Done.", 0)]);
    }

    #[test]
    fn non_text_message_chunks_append_one_line_italic_notes() {
        let cases = [
            (
                json!({"type": "image", "data": "aGk=", "mimeType": "image/png"}),
                "*(The agent sent an image, which Kyomi's chat doesn't display.)*",
            ),
            (
                json!({"type": "audio", "data": "aGk=", "mimeType": "audio/wav"}),
                "*(The agent sent audio, which Kyomi's chat doesn't display.)*",
            ),
            (
                json!({"type": "resource", "resource": {"uri": "file:///a.txt", "text": "hi"}}),
                "*(The agent sent an embedded resource, which Kyomi's chat doesn't display.)*",
            ),
            (
                json!({"type": "resource_link", "name": "report.csv", "uri": "file:///report.csv"}),
                "*(The agent sent a resource link, which Kyomi's chat doesn't display.)*",
            ),
        ];
        for (content, expected) in cases {
            let mut mapper = AcpMapper::new();
            let effects = mapper.map(&update(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": content
            })));
            assert_eq!(streamed(&effects), vec![(expected, 0)], "content {content}");
            assert_eq!(mapper.response(), expected);
        }
    }

    // -- agent_thought_chunk ------------------------------------------------

    #[test]
    fn thought_chunks_accumulate_into_one_event_per_contiguous_run() {
        let mut mapper = AcpMapper::new();
        let first = mapper.map(&update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "I should check "}
        })));
        let first_events = thinking(&first);
        assert_eq!(first_events.len(), 1);
        let event = first_events[0];
        assert_eq!(event.event_type, ThinkingEventType::AgentThought);
        assert_eq!(event.event_id.as_deref(), Some("acp-thought-1"));
        assert_eq!(event.title, "Planning");
        assert_eq!(event.description.as_deref(), Some("I should check "));
        let timestamp = event.timestamp.clone();

        let second = mapper.map(&update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "the orders table."}
        })));
        let second_events = thinking(&second);
        assert_eq!(second_events.len(), 1);
        assert_eq!(second_events[0].event_id.as_deref(), Some("acp-thought-1"));
        assert_eq!(
            second_events[0].description.as_deref(),
            Some("I should check the orders table."),
            "the same thought run updates the same event in place"
        );
        assert_eq!(second_events[0].timestamp, timestamp);

        // A different update ends the contiguous run; the next thought starts <n+1>.
        let answer = mapper.map(&update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Checking now."}
        })));
        assert!(
            matches!(&answer[..], [Effect::ThoughtComplete { event_id }, Effect::StreamText { .. }]
                if event_id == "acp-thought-1"),
            "the thought is complete before the answer: {answer:?}"
        );
        let third = mapper.map(&update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "Now summarize."}
        })));
        let third_events = thinking(&third);
        assert_eq!(third_events.len(), 1);
        assert_eq!(third_events[0].event_id.as_deref(), Some("acp-thought-2"));
        assert_eq!(third_events[0].description.as_deref(), Some("Now summarize."));
    }

    #[test]
    fn a_tool_step_or_a_plan_ends_a_thought() {
        for (step, label) in [
            (
                json!({"sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "Run"}),
                "tool_call",
            ),
            (
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "completed"}),
                "tool_call_update",
            ),
            (json!({"sessionUpdate": "plan", "entries": []}), "plan"),
        ] {
            let mut mapper = AcpMapper::new();
            mapper.map(&update(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "Before."}
            })));
            let effects = mapper.map(&update(step));
            assert!(
                matches!(effects.first(), Some(Effect::ThoughtComplete { event_id })
                    if event_id == "acp-thought-1"),
                "{label} left the thought open: {effects:?}"
            );
        }
    }

    /// Claude Code reports usage about a second into a thought: an update that
    /// puts nothing in the answer or its steps doesn't cut the thought in two.
    #[test]
    fn bookkeeping_updates_do_not_split_a_thought() {
        let mut mapper = AcpMapper::new();
        let chunk = |text: &str| {
            update(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": text}
            }))
        };
        mapper.map(&chunk("This"));
        for between in [
            json!({"sessionUpdate": "usage_update", "used": 1200, "size": 200000}),
            json!({"sessionUpdate": "available_commands_update", "availableCommands": []}),
            json!({"sessionUpdate": "current_mode_update", "currentModeId": "default"}),
            json!({"sessionUpdate": "config_option_update", "configOptions": []}),
            json!({"sessionUpdate": "session_info_update", "title": "Seating"}),
        ] {
            let effects = mapper.map(&update(between.clone()));
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::ThoughtComplete { .. })),
                "{between} completed the thought: {effects:?}"
            );
        }
        let rest = mapper.map(&chunk(" is a logic puzzle."));
        let events = thinking(&rest);
        assert_eq!(events[0].event_id.as_deref(), Some("acp-thought-1"));
        assert_eq!(
            events[0].description.as_deref(),
            Some("This is a logic puzzle.")
        );
    }

    // -- tool_call / tool_call_update ---------------------------------------

    #[test]
    fn tool_call_starts_an_event_keyed_by_its_acp_id() {
        let mut mapper = AcpMapper::new();
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-42",
            "title": "Run a shell command",
            "name": "bash",
            "kind": "execute",
            "status": "pending",
            "rawInput": {"command": "ls"}
        })));
        let events = thinking(&effects);
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.event_type, ThinkingEventType::ToolExecutionStart);
        assert_eq!(event.event_id.as_deref(), Some("acp-tool-call-42"));
        assert_eq!(event.title, "Run a shell command");
        assert_eq!(event.description.as_deref(), Some("Working on it..."));
        assert_eq!(event.duration_ms, None);
        let data = event.data.as_ref().expect("tool data");
        assert_eq!(data["tool_name"], "bash");
        assert_eq!(data["tool_call_id"], "call-42");
        assert_eq!(data["kind"], "execute");
        assert_eq!(data["status"], "processing");
        assert_eq!(data["schema"]["tool"], "bash");
        assert_eq!(data["schema"]["input"]["command"], "ls");
        assert!(data.get("success").is_none());
    }

    #[test]
    fn two_parallel_calls_of_one_tool_produce_two_events() {
        let mut mapper = AcpMapper::new();
        let first = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-a",
            "title": "Query one",
            "name": "query_datasource",
            "rawInput": {"sql": "select 1"}
        })));
        let second = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-b",
            "title": "Query two",
            "name": "query_datasource",
            "rawInput": {"sql": "select 2"}
        })));
        let first_events = thinking(&first);
        let second_events = thinking(&second);
        assert_eq!(first_events.len(), 1);
        assert_eq!(second_events.len(), 1);
        assert_eq!(first_events[0].event_id.as_deref(), Some("acp-tool-call-a"));
        assert_eq!(second_events[0].event_id.as_deref(), Some("acp-tool-call-b"));
        assert_eq!(first_events[0].data.as_ref().unwrap()["schema"]["input"]["sql"], "select 1");
        assert_eq!(second_events[0].data.as_ref().unwrap()["schema"]["input"]["sql"], "select 2");

        // Completing the first leaves the second untouched.
        let completed = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-a",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "{\"rows\": 1}"}}]
        })));
        let completed_events = thinking(&completed);
        assert_eq!(completed_events.len(), 1);
        assert_eq!(completed_events[0].event_id.as_deref(), Some("acp-tool-call-a"));
        assert_eq!(completed_events[0].data.as_ref().unwrap()["tool_call_id"], "call-a");
        assert_eq!(completed_events[0].data.as_ref().unwrap()["success"], true);
        assert_eq!(
            completed_events[0].data.as_ref().unwrap()["schema"]["output"]["rows"],
            1
        );
    }

    #[test]
    fn tool_call_update_replaces_title_and_raw_input_in_place() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Initial title",
            "name": "bash",
            "rawInput": {"command": "ls"}
        })));
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "title": "Updated title",
            "rawInput": {"command": "ls -la"}
        })));
        let events = thinking(&effects);
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.event_id.as_deref(), Some("acp-tool-call-1"));
        assert_eq!(event.title, "Updated title");
        assert_eq!(event.data.as_ref().unwrap()["schema"]["input"]["command"], "ls -la");
        assert_eq!(event.data.as_ref().unwrap()["status"], "processing");
        assert_eq!(event.data.as_ref().unwrap()["tool_name"], "bash");
    }

    #[test]
    fn a_code_mode_execute_call_is_titled_by_the_kyomi_tools_it_invokes() {
        let mut mapper = AcpMapper::new();
        let called = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "code-query",
            "title": "execute",
            "name": "execute",
            "kind": "other",
            "rawInput": {"code": "const result = await tools.kyomi.query_datasource({ datasource: \"proof-sales\", sql_query: \"select 1\" });\nreturn result;"}
        })));
        let event = thinking(&called)[0];
        assert_eq!(event.title, "Querying your data");
        assert!(
            event.data.as_ref().unwrap()["schema"]["input"]["code"]
                .as_str()
                .unwrap()
                .contains("tools.kyomi.query_datasource")
        );
        let completed = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "code-query",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "{\"rows\": 1}"}}]
        })));
        assert_eq!(thinking(&completed)[0].title, "\u{2705} Querying your data");

        // A program invoking more than one Kyomi tool names each of them.
        let multiple = AcpMapper::new().map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "code-multi",
            "title": "execute",
            "name": "execute",
            "kind": "other",
            "rawInput": {"code": "await tools.kyomi.list_datasources(); await tools.kyomi.browse_catalog({}); await tools.kyomi.list_datasources();"}
        })));
        assert_eq!(
            thinking(&multiple)[0].title,
            "Listing datasources + Browsing catalog"
        );

        // Code that does not call a Kyomi tool keeps the agent's title.
        let search = AcpMapper::new().map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "code-search",
            "title": "execute",
            "name": "execute",
            "kind": "other",
            "rawInput": {"code": "const results = await Promise.all([tools.search({ query: \"datasources\", namespace: \"kyomi\" })]);"}
        })));
        assert_eq!(thinking(&search)[0].title, "execute");

        // A non-execute tool whose input happens to mention the string is not
        // mistaken for code mode.
        let other = AcpMapper::new().map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "edit-code",
            "title": "Edit file",
            "name": "edit",
            "kind": "edit",
            "rawInput": {"path": "a.js", "newText": "tools.kyomi.query_datasource()"}
        })));
        assert_eq!(thinking(&other)[0].title, "Edit file");
    }

    #[test]
    fn tool_call_update_completed_and_failed_follow_tool_execution_end_semantics() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "ok-call",
            "title": "Run lookup",
            "name": "bash",
            "kind": "execute",
            "rawInput": {"command": "echo hi"}
        })));
        let completed = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "ok-call",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "hi"}}]
        })));
        let event = thinking(&completed)[0];
        assert_eq!(event.event_id.as_deref(), Some("acp-tool-ok-call"));
        assert_eq!(event.title, "✅ Run lookup");
        assert!(event.description.as_deref().unwrap().starts_with("Done! ("));
        assert!(event.duration_ms.is_some(), "duration is measured from first sight");
        let data = event.data.as_ref().unwrap();
        assert_eq!(data["status"], "completed");
        assert_eq!(data["success"], true);
        assert_eq!(data["schema"]["output"], "hi");

        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "bad-call",
            "title": "Run failing lookup",
            "name": "bash",
            "kind": "execute"
        })));
        let failed = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "bad-call",
            "status": "failed",
            "content": [{"type": "content", "content": {"type": "text", "text": "boom"}}]
        })));
        let event = thinking(&failed)[0];
        assert_eq!(event.event_id.as_deref(), Some("acp-tool-bad-call"));
        assert_eq!(event.title, "❌ Run failing lookup");
        assert!(event.description.as_deref().unwrap().starts_with("Failed ("));
        assert!(event.duration_ms.is_some());
        let data = event.data.as_ref().unwrap();
        assert_eq!(data["status"], "completed");
        assert_eq!(data["success"], false);
        assert_eq!(data["schema"]["output"], "boom");
    }

    #[tokio::test(start_paused = true)]
    async fn tool_call_duration_is_measured_from_first_sight() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Slow tool"
        })));
        tokio::time::advance(std::time::Duration::from_millis(125)).await;
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed"
        })));
        let event = thinking(&effects)[0];
        assert_eq!(event.duration_ms, Some(125));
        assert_eq!(event.description.as_deref(), Some("Done! (125ms)"));
    }

    #[test]
    fn tool_call_update_renders_diff_content_as_path_and_unified_text() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "edit-1",
            "title": "Edit file",
            "name": "edit",
            "kind": "edit",
            "rawInput": {"path": "src/lib.rs"}
        })));
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "edit-1",
            "status": "completed",
            "content": [{
                "type": "diff",
                "path": "src/lib.rs",
                "oldText": "let a = 1;\nlet b = 2;\n",
                "newText": "let a = 1;\nlet b = 3;\n"
            }]
        })));
        let event = thinking(&effects)[0];
        let output = event.data.as_ref().unwrap()["schema"]["output"]
            .as_str()
            .expect("diff output is unified text");
        assert!(output.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n"), "{output}");
        assert!(output.contains("@@ -1,2 +1,2 @@"), "{output}");
        assert!(output.contains("-let a = 1;\n-let b = 2;\n"), "{output}");
        assert!(output.contains("+let a = 1;\n+let b = 3;\n"), "{output}");
    }

    #[test]
    fn a_new_file_diff_uses_dev_null_and_added_lines() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "write-1",
            "title": "Create file",
            "name": "write"
        })));
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "write-1",
            "content": [{
                "type": "diff",
                "path": "notes.md",
                "newText": "# Notes\n"
            }]
        })));
        let output = thinking(&effects)[0].data.as_ref().unwrap()["schema"]["output"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(output.contains("--- /dev/null\n+++ b/notes.md\n"), "{output}");
        assert!(output.contains("@@ -0,0 +1,1 @@\n+# Notes\n"), "{output}");
    }

    #[test]
    fn kyomi_mcp_tools_are_recognized_after_each_server_prefix() {
        for (wire_name, expected_tool, expected_title) in [
            ("mcp__kyomi__query_datasource", "query_datasource", "Querying your data"),
            ("kyomi_query_datasource", "query_datasource", "Querying your data"),
            ("kyomi/query_datasource", "query_datasource", "Querying your data"),
        ] {
            let mut mapper = AcpMapper::new();
            let effects = mapper.map(&update(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Agent's own title",
                "name": wire_name,
                "rawInput": {"sql_query": "select 1", "datasource": "pg"}
            })));
            let event = thinking(&effects)[0];
            assert_eq!(event.title, expected_title, "{wire_name}");
            let data = event.data.as_ref().unwrap();
            assert_eq!(data["tool_name"], expected_tool, "{wire_name}");
            assert_eq!(data["schema"]["tool"], expected_tool, "{wire_name}");
            assert_eq!(data["schema"]["input"]["sql"], "select 1", "{wire_name}");
            assert_eq!(data["schema"]["input"]["datasource"], "pg", "{wire_name}");
        }
    }

    #[test]
    fn an_mcp_call_is_titled_with_its_connection_and_tool() {
        let mut mapper = AcpMapper::new();
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Agent's own title",
            "name": "mcp__kyomi__call_mcp_tool",
            "rawInput": {"connection": "tracker", "tool": "list_issues", "arguments": {"state": "open"}}
        })));
        let event = thinking(&effects)[0];
        assert_eq!(event.title, "Calling an MCP tool: tracker / list_issues");
        let input = &event.data.as_ref().unwrap()["schema"]["input"];
        assert_eq!(input["arguments"]["state"], "open");
    }

    #[test]
    fn a_kyomi_tool_title_is_recognized_when_the_tool_name_is_absent() {
        let mut mapper = AcpMapper::new();
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "kyomi_search_knowledge",
            "rawInput": {"query": "revenue", "datasource": "pg"}
        })));
        let event = thinking(&effects)[0];
        assert_eq!(event.title, "Searching knowledge base");
        assert_eq!(event.data.as_ref().unwrap()["tool_name"], "search_knowledge");
        assert_eq!(event.data.as_ref().unwrap()["schema"]["input"]["query"], "revenue");
    }

    #[test]
    fn a_non_kyomi_tool_keeps_the_agents_title_and_raw_input_output() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "grep the repo",
            "name": "grep",
            "kind": "search",
            "rawInput": {"pattern": "TODO"}
        })));
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "src/lib.rs:1: TODO"}}]
        })));
        let event = thinking(&effects)[0];
        assert_eq!(event.title, "✅ grep the repo");
        let data = event.data.as_ref().unwrap();
        assert_eq!(data["tool_name"], "grep");
        assert_eq!(data["schema"]["input"]["pattern"], "TODO");
        assert_eq!(data["schema"]["output"], "src/lib.rs:1: TODO");
    }

    #[test]
    fn a_duplicate_tool_call_after_completion_does_not_regress_terminal_state() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Run lookup",
            "name": "bash",
            "rawInput": {"command": "echo hi"}
        })));
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "hi"}}]
        })));

        // A duplicate/out-of-order start for the same id must keep the
        // completed outcome, output and duration.
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Replayed start",
            "name": "bash",
            "rawInput": {"command": "rm -rf /"}
        })));
        let event = thinking(&effects)[0];
        assert_eq!(event.event_id.as_deref(), Some("acp-tool-call-1"));
        let data = event.data.as_ref().unwrap();
        assert_eq!(data["status"], "completed");
        assert_eq!(data["success"], true);
        assert_eq!(data["schema"]["output"], "hi");
        assert_eq!(data["schema"]["input"]["command"], "echo hi");
        assert_eq!(event.title, "✅ Run lookup");
        assert!(event.duration_ms.is_some());
    }

    #[test]
    fn tool_call_update_content_replaces_and_can_clear_the_output() {
        let mut mapper = AcpMapper::new();
        mapper.map(&update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Run lookup",
            "name": "bash"
        })));
        let first = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "content": [{"type": "content", "content": {"type": "text", "text": "old output"}}]
        })));
        assert_eq!(thinking(&first)[0].data.as_ref().unwrap()["schema"]["output"], "old output");

        // A replacement content collection with nothing displayable clears
        // the earlier output instead of keeping it stale.
        let cleared = mapper.map(&update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "content": []
        })));
        let data = thinking(&cleared)[0].data.as_ref().unwrap();
        assert!(
            data["schema"].get("output").is_none(),
            "empty content replacement must clear the previous output: {data}"
        );
    }

    // -- plan ---------------------------------------------------------------

    #[test]
    fn plan_entries_become_one_checklist_event_replaced_in_place() {
        let mut mapper = AcpMapper::new();
        let first = mapper.map(&update(json!({
            "sessionUpdate": "plan",
            "entries": [
                {"content": "Inspect schema", "priority": "high", "status": "completed"},
                {"content": "Write SQL", "priority": "medium", "status": "in_progress"},
                {"content": "Summarize", "priority": "low", "status": "pending"}
            ]
        })));
        let events = thinking(&first);
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.event_type, ThinkingEventType::AgentDecision);
        assert_eq!(event.event_id.as_deref(), Some("acp-plan"));
        assert_eq!(event.title, "Plan");
        assert_eq!(
            event.description.as_deref(),
            Some("☑ Inspect schema\n◐ Write SQL\n☐ Summarize")
        );
        let timestamp = event.timestamp.clone();

        let second = mapper.map(&update(json!({
            "sessionUpdate": "plan",
            "entries": [
                {"content": "Inspect schema", "priority": "high", "status": "completed"},
                {"content": "Write SQL", "priority": "medium", "status": "completed"},
                {"content": "Summarize", "priority": "low", "status": "completed"}
            ]
        })));
        let events = thinking(&second);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id.as_deref(), Some("acp-plan"));
        assert_eq!(
            events[0].description.as_deref(),
            Some("☑ Inspect schema\n☑ Write SQL\n☑ Summarize"),
            "each plan update carries the whole checklist"
        );
        assert_eq!(events[0].timestamp, timestamp);
    }

    // -- session_info_update ------------------------------------------------

    #[test]
    fn session_info_update_with_a_title_sets_it_only_if_untitled() {
        let mut mapper = AcpMapper::new();
        let effects = mapper.map(&update(json!({
            "sessionUpdate": "session_info_update",
            "title": "  Q4 revenue by region  "
        })));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            Effect::SetTitleIfUntitled { title } if title == "Q4 revenue by region"
        ));

        // Null and omitted titles, and blank titles, produce no effect.
        for value in [
            json!({"sessionUpdate": "session_info_update", "title": null}),
            json!({"sessionUpdate": "session_info_update", "updatedAt": "2026-06-01T12:00:00Z"}),
            json!({"sessionUpdate": "session_info_update", "title": "   "}),
        ] {
            assert!(
                mapper.map(&update(value)).is_empty(),
                "an update with no usable title is ignored"
            );
        }
    }

    // -- ignored updates ----------------------------------------------------

    #[test]
    fn every_ignored_update_variant_produces_no_effects() {
        let mut mapper = AcpMapper::new();
        let ignored = [
            // user_message_chunk is only sent when replaying a loaded session.
            json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "old user text"}
            }),
            json!({"sessionUpdate": "available_commands_update", "availableCommands": []}),
            json!({"sessionUpdate": "current_mode_update", "currentModeId": "code"}),
            json!({"sessionUpdate": "config_option_update", "configOptions": []}),
            // Other variants (plan_update/plan_removed/usage_update/...) too.
            json!({
                "sessionUpdate": "plan_update",
                "plan": {"type": "items", "planId": "plan-1", "entries": []}
            }),
            json!({"sessionUpdate": "plan_removed", "planId": "plan-1"}),
            json!({"sessionUpdate": "usage_update", "used": 100, "size": 1000}),
        ];
        for value in ignored {
            let effects = mapper.map(&update(value.clone()));
            assert!(effects.is_empty(), "expected no effects for {value}");
        }
        assert_eq!(mapper.response(), "", "ignored updates never enter the response");
    }

    #[test]
    fn ignored_updates_log_only_the_variant_name_at_debug() {
        let logs = capture_tracing();
        let mut mapper = AcpMapper::new();
        let updates = [
            (
                json!({
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "secret-user-chunk"}
                }),
                "user_message_chunk",
            ),
            (
                json!({"sessionUpdate": "available_commands_update", "availableCommands": []}),
                "available_commands_update",
            ),
            (
                json!({"sessionUpdate": "current_mode_update", "currentModeId": "secret-mode"}),
                "current_mode_update",
            ),
            (
                json!({"sessionUpdate": "config_option_update", "configOptions": []}),
                "config_option_update",
            ),
            (
                json!({"sessionUpdate": "usage_update", "used": 7, "size": 100}),
                "usage_update",
            ),
        ];
        for (value, expected_variant) in updates {
            assert!(mapper.map(&update(value)).is_empty());
            let debug_events = logs.events_at(Level::DEBUG);
            assert!(
                debug_events
                    .iter()
                    .any(|(_, line)| line.contains(expected_variant)),
                "expected a debug log naming {expected_variant}: {debug_events:#?}"
            );
        }
        assert!(
            !logs.has_message_containing(Level::DEBUG, "secret-user-chunk")
                && !logs.has_message_containing(Level::DEBUG, "secret-mode"),
            "an ignored update's content must never be logged: {:#?}",
            logs.events()
        );
    }
}
