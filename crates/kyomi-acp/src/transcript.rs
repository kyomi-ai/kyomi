// SPDX-License-Identifier: AGPL-3.0-or-later

//! The prior conversation transcript given to a new ACP session (design §4.1).
//!
//! The first prompt of every new ACP session carries, after Kyomi's preamble
//! and before the user's new text, the chat's earlier messages as one
//! role-labelled text block. Kyomi's database is the source of truth for the
//! conversation (the ACP session is a disposable execution cache), and the
//! messages are read through `kyomi_auth::chat_service`'s stored-message read,
//! so content is decrypted and in stored order.
//!
//! Each message is rendered as `User: <content>` or `Assistant: <content>`,
//! with blocks separated by a blank line.

use kyomi_auth::chat_service::{self, MessageItem};
use kyomi_core::DbPool;
use tracing::debug;

/// `get_session_messages` returns messages oldest-first, so its limit must not
/// cut off the recent turns. Every stored user/assistant message is part of
/// the transcript.
const ALL_STORED_MESSAGES: i64 = i64::MAX;

/// Format stored user/assistant messages as one role-labelled text block.
///
/// Returns `None` when there is nothing to show. Messages that are not user or
/// assistant messages are skipped; the stored order is preserved.
pub fn format_transcript(messages: &[MessageItem]) -> Option<String> {
    let blocks: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            let role = match message.message_type.as_str() {
                "user" => "User",
                "assistant" => "Assistant",
                _ => return None,
            };
            Some(format!("{role}: {}", message.content))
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
/// `current_assistant_message_id` is the assistant placeholder row the durable
/// dispatcher created for this turn. Only messages stored before that row are
/// part of the prior conversation. The durable store's claim moves this turn's
/// user message after the placeholder, so truncating at the placeholder leaves
/// out both of this turn's rows and keeps every earlier message, including a
/// prior history that ends on a user message. Returns `None` on the first turn
/// of a chat, when no earlier user/assistant message exists, and when the
/// placeholder row is not among the stored messages (the boundary is unknown).
pub async fn build_prior_transcript(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    current_assistant_message_id: &str,
) -> kyomi_core::Result<Option<String>> {
    let messages = chat_service::get_session_messages(
        db,
        encryption_key,
        session_id,
        ALL_STORED_MESSAGES,
    )
    .await?;

    // Everything before this turn's assistant placeholder is the prior
    // conversation. The current turn's user message sorts after the
    // placeholder (ConversationStore::claim moves its `created_at` past the
    // placeholder), so truncating here excludes both current-turn rows without
    // touching an earlier user-only turn.
    let Some(index) = messages
        .iter()
        .position(|message| message.message_id == current_assistant_message_id)
    else {
        debug!(
            assistant_message_id = current_assistant_message_id,
            "assistant placeholder not among stored messages; omitting the prior transcript"
        );
        return Ok(None);
    };

    Ok(format_transcript(&messages[..index]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, Utc};
    use kyomi_auth::chat_service::MessageStatus;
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
            let sq = sqlite_pool(&db);
            seed_user(sq, "user-a", "user-a@test.local").await;
            seed_workspace(sq, "ws-1", "user-a").await;
            seed_membership(sq, "ws-1", "user-a", "workspace_admin", true).await;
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

        async fn prior(&self) -> Option<String> {
            build_prior_transcript(&self.db, &self.key, &self.session_id, "placeholder")
                .await
                .expect("transcript")
        }
    }

    #[tokio::test]
    async fn prior_transcript_is_built_in_order_from_stored_messages() {
        let chat = Chat::new().await;
        chat.user("What was Q4 revenue?", "u1", at(0)).await;
        chat.assistant("Q4 revenue was $4.2M.", "a1", at(1)).await;
        chat.user("Break it down by region.", "u2", at(2)).await;
        chat.assistant("North: $2.1M, South: $2.1M.", "a2", at(3)).await;
        // The current turn's rows in production order: the durable dispatcher
        // wrote the assistant placeholder at submit, and claim moved the
        // turn's user message after it.
        chat.placeholder("placeholder", at(4)).await;
        chat.user("And for Q1?", "u3", at(5)).await;

        assert_eq!(
            chat.prior().await.as_deref(),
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
        assert_eq!(chat.prior().await, None);
    }

    #[tokio::test]
    async fn a_prior_user_only_turn_is_kept_in_the_transcript() {
        // A prior "Skip AI response" turn stores one user row and no assistant
        // row. It must survive the current turn's placeholder boundary.
        let chat = Chat::new().await;
        chat.user("Earlier skipped question", "u1", at(0)).await;
        chat.placeholder("placeholder", at(1)).await;
        chat.user("Current question", "u2", at(2)).await;

        assert_eq!(
            chat.prior().await.as_deref(),
            Some("User: Earlier skipped question")
        );
    }

    #[tokio::test]
    async fn a_missing_placeholder_row_omits_the_transcript() {
        let chat = Chat::new().await;
        chat.user("Question", "u1", at(0)).await;
        chat.assistant("Answer", "a1", at(1)).await;

        let transcript =
            build_prior_transcript(&chat.db, &chat.key, &chat.session_id, "no-such-row")
                .await
                .expect("transcript");
        assert_eq!(
            transcript, None,
            "without the placeholder row the current-turn boundary is unknown"
        );
    }

    fn item(message_type: &str, content: &str) -> MessageItem {
        MessageItem {
            message_id: format!("id-{message_type}-{content}"),
            message_type: message_type.to_string(),
            content: content.to_string(),
            timestamp: None,
            model: None,
            pinned: false,
            metadata: serde_json::Value::Null,
            status: "complete".to_string(),
            thinking_events: Vec::new(),
            token_usage: None,
            current_time_user_tz: None,
            sent_by_user_id: None,
            sent_by: None,
        }
    }

    #[test]
    fn format_transcript_keeps_content_order_and_skips_non_conversation_rows() {
        let rows = [
            item("user", "  spaced question  "),
            item("tool", "tool output"),
            item("assistant", "Answer"),
            item("system", "system prompt"),
        ];
        assert_eq!(
            format_transcript(&rows).as_deref(),
            Some("User:   spaced question  \n\nAssistant: Answer"),
            "stored content stays verbatim and non-conversation roles are skipped"
        );
        assert_eq!(format_transcript(&[]), None);
    }
}
