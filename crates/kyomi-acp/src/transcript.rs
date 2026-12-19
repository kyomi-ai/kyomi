// SPDX-License-Identifier: AGPL-3.0-or-later

//! The prior conversation transcript given to a new ACP session (design §4.1).
//!
//! The first prompt of every new ACP session carries, after Kyomi's preamble
//! and before the user's new text, the chat's earlier messages as one
//! role-labelled text block. Kyomi's database is the source of truth for the
//! conversation (the ACP session is a disposable execution cache), and the
//! messages are read through `kyomi_auth::chat_service::get_agent_messages`,
//! so content is decrypted, empty assistant placeholders and other reads'
//! queued-turn rows are skipped, and rows come in `(created_at, message_id)`
//! order.
//!
//! Each message is rendered as `User: <content>` or `Assistant: <content>`,
//! with blocks separated by a blank line.

use kyomi_auth::chat_service::{self, AgentMessage};
use kyomi_core::DbPool;

/// A message that belongs in the conversation transcript: a user message, or
/// a final assistant answer (an assistant row with no tool calls). Tool rows
/// and intermediate assistant tool-call rows are not part of it.
fn is_transcript_message(message: &AgentMessage) -> bool {
    message.role == "user" || (message.role == "assistant" && message.tool_calls.is_none())
}

/// Format stored user/assistant messages as one role-labelled text block.
///
/// Returns `None` when there is nothing to show. Only user messages and final
/// assistant answers are rendered; the stored order is preserved and content
/// is kept verbatim.
pub fn format_transcript(messages: &[AgentMessage]) -> Option<String> {
    let blocks: Vec<String> = messages
        .iter()
        .filter(|message| is_transcript_message(message))
        .map(|message| {
            let role = if message.role == "user" {
                "User"
            } else {
                "Assistant"
            };
            format!("{role}: {}", message.content)
        })
        .collect();
    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join("\n\n"))
    }
}

/// Build the transcript of the chat's messages *before* the current turn.
///
/// Call this while the current turn's durable run is running (the worker has
/// claimed it, and `current_assistant_message_id` is that turn's assistant
/// placeholder). It returns every earlier user message and final assistant
/// answer in stored `(created_at, message_id)` order — including answers that
/// finished after a later turn was queued, and a prior user-only turn with no
/// assistant reply — while leaving out:
///
/// - this turn's assistant row (`current_assistant_message_id`),
/// - this turn's user message (the last conversation message while its run
///   is running),
/// - other queued turns' user messages and empty placeholders, which
///   `get_agent_messages` excludes while a run is active.
///
/// Returns `None` on the first turn of a chat, when no earlier conversation
/// message exists.
pub async fn build_prior_transcript(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    current_assistant_message_id: &str,
) -> kyomi_core::Result<Option<String>> {
    let messages = chat_service::get_agent_messages(db, encryption_key, session_id, None).await?;
    let mut prior: Vec<AgentMessage> = messages
        .into_iter()
        .filter(is_transcript_message)
        .filter(|message| message.message_id != current_assistant_message_id)
        .collect();

    // The current turn's user message is the last conversation-level message
    // stored while its run is running; queued future turns are already left
    // out by `get_agent_messages` and their placeholders are empty, so no
    // earlier message can follow it. Drop it, keeping every prior message
    // (including a prior turn that ended on a user message).
    if prior.last().is_some_and(|message| message.role == "user") {
        prior.pop();
    }

    Ok(format_transcript(&prior))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::{ConversationId, RunId, RunState};
    use chrono::{DateTime, Duration, Utc};
    use kyomi_auth::chat_service::{
        ChatDispatchOutcome, ChatDispatchParams, MessageStatus, prepare_chat_dispatch,
    };
    use kyomi_auth::conversation_events::ConversationStore;
    use kyomi_test_db::{seed_membership, seed_user, seed_workspace, sqlite_pool, test_pool};

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(seconds)
    }

    /// A real migrated test database holding one chat for `user-a`.
    struct Chat {
        db: DbPool,
        key: [u8; 32],
        session_id: String,
    }

    impl Chat {
        async fn new() -> Self {
            let db = test_pool().await;
            seed_chat_owner(&db).await;
            let session_id = uuid::Uuid::new_v4().to_string();
            chat_service::create_session_with_id(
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
            Self {
                db,
                key: [9u8; 32],
                session_id,
            }
        }

        /// Insert a stored message and pin its `created_at` so the stored order
        /// is deterministic.
        async fn message(
            &self,
            role: &str,
            content: &str,
            message_id: &str,
            created_at: DateTime<Utc>,
            status: MessageStatus,
        ) -> String {
            let id = chat_service::add_message(
                &self.db,
                &self.key,
                &self.session_id,
                role,
                content,
                None,
                Some(message_id),
                None,
                None,
                None,
                None,
                None,
                None,
                status,
            )
            .await
            .expect("add message");
            kyomi_core::db_execute!(
                &self.db,
                "UPDATE chat_messages SET created_at = $1 WHERE message_id = $2",
                created_at,
                id.as_str()
            )
            .expect("pin created_at");
            id
        }

        async fn user(&self, content: &str, message_id: &str, created_at: DateTime<Utc>) {
            self.message("user", content, message_id, created_at, MessageStatus::Complete)
                .await;
        }

        async fn assistant(&self, content: &str, message_id: &str, created_at: DateTime<Utc>) {
            self.message(
                "assistant",
                content,
                message_id,
                created_at,
                MessageStatus::Complete,
            )
            .await;
        }

        async fn placeholder(&self, message_id: &str, created_at: DateTime<Utc>) {
            self.message(
                "assistant",
                "",
                message_id,
                created_at,
                MessageStatus::InProgress,
            )
            .await;
        }

        async fn prior(&self, placeholder_id: &str) -> Option<String> {
            build_prior_transcript(&self.db, &self.key, &self.session_id, placeholder_id)
                .await
                .expect("transcript")
        }
    }

    async fn seed_chat_owner(db: &DbPool) {
        let sq = sqlite_pool(db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_membership(sq, "ws-1", "user-a", "workspace_admin", true).await;
    }

    #[tokio::test]
    async fn prior_transcript_is_built_in_order_from_stored_messages() {
        let chat = Chat::new().await;
        chat.user("What was Q4 revenue?", "u1", at(0)).await;
        chat.assistant("Q4 revenue was $4.2M.", "a1", at(1)).await;
        chat.user("Break it down by region.", "u2", at(2)).await;
        chat.assistant("North: $2.1M, South: $2.1M.", "a2", at(3)).await;
        // The current turn's rows: the durable dispatcher wrote the assistant
        // placeholder at submit, and claim moved the turn's user message after
        // it.
        chat.placeholder("placeholder", at(4)).await;
        chat.user("And for Q1?", "u3", at(5)).await;

        assert_eq!(
            chat.prior("placeholder").await.as_deref(),
            Some(
                "User: What was Q4 revenue?\n\n\
                 Assistant: Q4 revenue was $4.2M.\n\n\
                 User: Break it down by region.\n\n\
                 Assistant: North: $2.1M, South: $2.1M."
            ),
            "stored messages in order, role-labelled, without this turn's rows"
        );
    }

    #[tokio::test]
    async fn first_turn_of_a_new_chat_has_no_prior_transcript() {
        let chat = Chat::new().await;
        chat.placeholder("placeholder", at(0)).await;
        chat.user("First question", "u1", at(1)).await;
        assert_eq!(chat.prior("placeholder").await, None);
    }

    #[tokio::test]
    async fn a_prior_user_only_turn_is_kept_in_the_transcript() {
        // A prior "Skip AI response" turn stores one user row and no assistant
        // row. It must survive the current turn's boundary.
        let chat = Chat::new().await;
        chat.user("Earlier skipped question", "u1", at(0)).await;
        chat.placeholder("placeholder", at(1)).await;
        chat.user("Current question", "u2", at(2)).await;

        assert_eq!(
            chat.prior("placeholder").await.as_deref(),
            Some("User: Earlier skipped question")
        );
    }

    async fn dispatch(
        db: &DbPool,
        key: &[u8; 32],
        session_id: &str,
        message: &str,
        is_new_session: bool,
    ) -> ChatDispatchOutcome {
        prepare_chat_dispatch(ChatDispatchParams {
            db,
            encryption_key: key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id,
            is_new_session,
            message,
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: false,
            client_msg_id: None,
            execution_context: None,
            chat_backend: None,
            owner_instance: "test-instance",
        })
        .await
        .expect("prepare chat dispatch")
    }

    /// The durable submit/claim/finish path: turn 1 is still running when
    /// turn 2 is queued, so finishing turn 1 moves its assistant projection
    /// after turn 2's placeholder. Turn 2's prior transcript must still hold
    /// turn 1's answer, and a queued turn 3 must not leak in.
    #[tokio::test]
    async fn a_completed_answer_is_kept_when_it_sorts_after_a_later_placeholder() {
        let db = test_pool().await;
        seed_chat_owner(&db).await;
        let key = [9u8; 32];
        let session_id = uuid::Uuid::new_v4().to_string();
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let conversation = ConversationId(session_id.clone());
        let sid = session_id.as_str();

        // Turn 1 is submitted and claimed; the first turn has no prior
        // transcript.
        let ChatDispatchOutcome::Ready {
            user_message_id: u1,
            assistant_message_id: a1,
            run_id: r1,
            ..
        } = dispatch(&db, &key, sid, "First question", true).await
        else {
            panic!("turn 1 must be ready");
        };
        let claimed1 = store
            .claim(&conversation, &RunId(r1.clone()), "worker-1", 1000, 60_000)
            .await
            .expect("claim turn 1");
        let lease1 = claimed1.snapshot.lease.expect("turn 1 lease");
        assert_eq!(
            build_prior_transcript(&db, &key, sid, &a1)
                .await
                .expect("transcript"),
            None,
            "the first turn of a chat has no prior transcript"
        );

        // Turn 2 is queued (u2 + p2) while turn 1 is still running.
        let ChatDispatchOutcome::Ready {
            user_message_id: u2,
            assistant_message_id: p2,
            run_id: r2,
            ..
        } = dispatch(&db, &key, sid, "Second question", false).await
        else {
            panic!("turn 2 must be ready");
        };

        // Turn 1 finishes, moving its assistant projection after p2; then
        // turn 2 is claimed, moving u2 after that answer.
        store
            .finish(
                &conversation,
                &RunId(r1.clone()),
                &lease1,
                2000,
                RunState::Completed,
                "First answer",
            )
            .await
            .expect("finish turn 1");
        store
            .claim(&conversation, &RunId(r2.clone()), "worker-2", 3000, 60_000)
            .await
            .expect("claim turn 2");

        // Prove the ordering that used to break the boundary: turn 2's
        // placeholder sorts before turn 1's completed assistant answer.
        let stored = chat_service::get_session_messages(&db, &key, sid, 100)
            .await
            .expect("stored messages");
        let ids: Vec<&str> = stored.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![u1.as_str(), p2.as_str(), a1.as_str(), u2.as_str()],
            "stored projection order: turn 2's placeholder sorts before turn 1's answer and turn 2's user row sorts last"
        );

        // A third turn queued while turn 2 runs belongs to no prior turn.
        assert!(matches!(
            dispatch(&db, &key, sid, "Third question", false).await,
            ChatDispatchOutcome::Ready { .. }
        ));

        assert_eq!(
            build_prior_transcript(&db, &key, sid, &p2)
                .await
                .expect("transcript")
                .as_deref(),
            Some("User: First question\n\nAssistant: First answer"),
            "turn 1's answer is prior history, and queued turn 3 is not"
        );
    }

    fn message(message_id: &str, role: &str, content: &str, tool_calls: bool) -> AgentMessage {
        AgentMessage {
            message_id: message_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            tool_calls: tool_calls.then(|| serde_json::json!([])),
            tool_call_id: None,
            tool_name: None,
            sent_by_user_id: None,
            current_time_user_tz: None,
            message_source: None,
            provider_content: None,
        }
    }

    #[test]
    fn format_transcript_keeps_content_order_and_skips_non_conversation_rows() {
        let rows = [
            message("u1", "user", "  spaced question  ", false),
            message("t1", "tool", "tool output", false),
            message("a-tool", "assistant", "calling a tool", true),
            message("a1", "assistant", "Answer", false),
            message("s1", "system", "system prompt", false),
        ];
        assert_eq!(
            format_transcript(&rows).as_deref(),
            Some("User:   spaced question  \n\nAssistant: Answer"),
            "stored content stays verbatim and only user/final assistant rows are kept"
        );
        assert_eq!(format_transcript(&[]), None);
    }
}
