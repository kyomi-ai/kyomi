// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat components — WebSocket client, state machine, thinking events, message rendering, input, etc.

pub mod agent_message_body;
pub mod agent_thinking;
pub mod chat_engine;
pub mod chat_input;
pub mod chat_state;
pub mod chat_run_store;
pub mod copilot_chat;
pub mod inline_editable_title;
pub mod agent_options;
pub mod local_agent_error;
pub mod local_agent_footer;
mod local_agent_permission;
pub mod thinking;
pub mod tool_schema_renderer;
pub mod websocket_client;

pub use agent_message_body::AgentMessageBody;
pub use agent_thinking::AgentThinking;
pub use chat_engine::{BeforeSendHook, ChatEngine, ChatEngineConfig, SessionMode};
pub use chat_input::ChatInput;
pub use chat_state::{ChatState, ChatStateMachine};
pub use copilot_chat::CopilotChat;
pub use inline_editable_title::InlineEditableTitle;
pub use agent_options::{AgentOptionsStore, LocalAgentOptionsControl, OptionsChat};
pub use local_agent_error::LocalAgentErrorControls;
pub use local_agent_footer::LocalAgentFooterLabel;
pub(crate) use local_agent_permission::LocalAgentPermissionCard;
pub use thinking::{
    ThinkingEvent, ThinkingManager, ThinkingState, TokenUsage, process_thinking_event,
};
pub use websocket_client::{CloseRecord, WebSocketContext, WebSocketProvider, WsDiagnostics};
