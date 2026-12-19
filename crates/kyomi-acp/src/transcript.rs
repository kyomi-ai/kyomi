// SPDX-License-Identifier: AGPL-3.0-or-later

//! The prior conversation transcript given to a new ACP session (design §4.1).
//!
//! The first prompt of every new ACP session carries, after Kyomi's preamble
//! and before the user's new text, the chat's earlier messages as one
//! role-labelled text block. Kyomi's database is the source of truth for the
//! conversation (the ACP session is a disposable execution cache);
//! [`build_prior_transcript`] reads the rows through
//! `kyomi_auth::chat_service::get_prior_session_messages`, which resolves this
//! turn's durable run from its assistant placeholder and leaves out this turn
//! and any later or active turns' rows.
//!
//! Each message is rendered as `User: <content>` or `Assistant: <content>`,
//! with blocks separated by a blank line.

use kyomi_auth::chat_service::{self, MessageItem};
use kyomi_core::DbPool;

/// `get_prior_session_messages` returns messages oldest-first, so its limit
/// must not cut off the recent turns. Every prior user/assistant message is
/// part of the transcript.
const ALL_STORED_MESSAGES: i64 = i64::MAX;

/// Format stored user/assistant messages as one role-labelled text block.
///
/// Returns `None` when there is nothing to show. Only user messages and
/// assistant answers with text are rendered; the stored order is preserved and
/// content is kept verbatim.
pub fn format_transcript(messages: &[MessageItem]) -> Option<String> {
    let blocks: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            let role = match message.message_type.as_str() {
                "user" => "User",
                "assistant" if !message.content.trim().is_empty() => "Assistant",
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
/// `current_assistant_message_id` is this turn's assistant placeholder: the
/// durable run that owns it provides the boundary, so this turn's user and
/// assistant rows, later turns' rows (queued, terminalized or not) and any
/// unowned row stored after this turn was submitted — including a skip-AI
/// message stored before the run is claimed — are left out. Every earlier user
/// message and final assistant answer is kept in stored order, including a
/// prior turn that ended on a user message. Returns `None` on the first turn
/// of a chat or when no earlier conversation message exists.
pub async fn build_prior_transcript(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    current_assistant_message_id: &str,
) -> kyomi_core::Result<Option<String>> {
    let messages = chat_service::get_prior_session_messages(
        db,
        encryption_key,
        session_id,
        current_assistant_message_id,
        ALL_STORED_MESSAGES,
    )
    .await?;
    Ok(format_transcript(&messages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::{ConversationId, Lease, RunId, RunState};
    use kyomi_auth::chat_service::{
        ChatDispatchOutcome, ChatDispatchParams, MessageStatus, NewMessage, insert_message,
        prepare_chat_dispatch,
    };
    use kyomi_auth::conversation_events::ConversationStore;
    use kyomi_test_db::{seed_membership, seed_user, seed_workspace, test_pool};

    const KEY: [u8; 32] = [9u8; 32];
    const WRONG_KEY: [u8; 32] = [8u8; 32];

    async fn seed_chat_owner(db: &DbPool) {
        let sq = kyomi_test_db::sqlite_pool(db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_membership(sq, "ws-1", "user-a", "workspace_admin", true).await;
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

    async fn dispatch_skip_ai(
        db: &DbPool,
        key: &[u8; 32],
        session_id: &str,
        message: &str,
    ) -> ChatDispatchOutcome {
        prepare_chat_dispatch(ChatDispatchParams {
            db,
            encryption_key: key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id,
            is_new_session: false,
            message,
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: true,
            client_msg_id: None,
            execution_context: None,
            chat_backend: None,
            owner_instance: "test-instance",
        })
        .await
        .expect("prepare skip-AI dispatch")
    }

    async fn claim(store: &ConversationStore<'_>, sid: &str, run_id: &str, worker: &str) -> Lease {
        store
            .claim(
                &ConversationId(sid.to_string()),
                &RunId(run_id.to_string()),
                worker,
                1000,
                60_000,
            )
            .await
            .expect("claim run")
            .snapshot
            .lease
            .expect("claimed run lease")
    }

    fn message(message_id: &str, message_type: &str, content: &str) -> MessageItem {
        MessageItem {
            message_id: message_id.to_string(),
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
    fn format_transcript_keeps_content_order_and_skips_non_conversation_or_empty_rows() {
        let rows = [
            message("u1", "user", "  spaced question  "),
            message("t1", "tool", "tool output"),
            message("a-empty", "assistant", "   "),
            message("a1", "assistant", "Answer"),
            message("s1", "system", "system prompt"),
        ];
        assert_eq!(
            format_transcript(&rows).as_deref(),
            Some("User:   spaced question  \n\nAssistant: Answer"),
            "stored content stays verbatim; non-conversation and empty assistant rows are skipped"
        );
        assert_eq!(format_transcript(&[]), None);
    }

    /// The durable submit/claim/finish path: turn 1 is still running when
    /// turn 2 is queued, so finishing turn 1 moves its assistant projection
    /// after turn 2's placeholder. Turn 2's prior transcript must still hold
    /// turn 1's answer, and a queued turn 3 that then terminalizes must not
    /// leak in.
    #[tokio::test]
    async fn a_completed_answer_is_kept_when_it_sorts_after_a_later_placeholder() {
        let db = test_pool().await;
        seed_chat_owner(&db).await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let sid = session_id.as_str();
        let store = ConversationStore::new(&db, &KEY, "user-a", "ws-1");
        let conversation = ConversationId(session_id.clone());

        // Turn 1 is submitted and claimed; the first turn has no prior
        // transcript.
        let ChatDispatchOutcome::Ready {
            user_message_id: u1,
            assistant_message_id: a1,
            run_id: r1,
            ..
        } = dispatch(&db, &KEY, sid, "First question", true).await
        else {
            panic!("turn 1 must be ready");
        };
        let lease1 = claim(&store, sid, &r1, "worker-1").await;
        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &a1)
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
        } = dispatch(&db, &KEY, sid, "Second question", false).await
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
        claim(&store, sid, &r2, "worker-2").await;

        // Prove the ordering that used to break the boundary: turn 2's
        // placeholder sorts before turn 1's completed assistant answer.
        let stored = chat_service::get_session_messages(&db, &KEY, sid, 100)
            .await
            .expect("stored messages");
        let ids: Vec<&str> = stored.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![u1.as_str(), p2.as_str(), a1.as_str(), u2.as_str()],
            "stored projection order: turn 2's placeholder sorts before turn 1's answer and turn 2's user row sorts last"
        );

        // A third turn queued while turn 2 runs belongs to no prior turn.
        let ChatDispatchOutcome::Ready {
            user_message_id: u3,
            run_id: r3,
            ..
        } = dispatch(&db, &KEY, sid, "Third question", false).await
        else {
            panic!("turn 3 must be ready");
        };
        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &p2)
                .await
                .expect("transcript")
                .as_deref(),
            Some("User: First question\n\nAssistant: First answer"),
            "turn 1's answer is prior history, and queued turn 3 is not"
        );

        // Turn 3 terminalizes while still after turn 2: its rows still belong
        // after this run and must not enter turn 2's prior transcript.
        store
            .cancel(&conversation, &RunId(r3.clone()), 4000)
            .await
            .expect("cancel queued turn 3");
        let stored = chat_service::get_session_messages(&db, &KEY, sid, 100)
            .await
            .expect("stored messages");
        assert!(
            stored.iter().any(|m| m.message_id == u3),
            "turn 3's user row is stored after turn 2's user row"
        );
        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &p2)
                .await
                .expect("transcript")
                .as_deref(),
            Some("User: First question\n\nAssistant: First answer"),
            "a terminalized later turn is still not prior history"
        );
    }

    #[tokio::test]
    async fn a_user_message_stored_after_claim_is_not_prior_history() {
        let db = test_pool().await;
        seed_chat_owner(&db).await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let sid = session_id.as_str();
        let store = ConversationStore::new(&db, &KEY, "user-a", "ws-1");

        let ChatDispatchOutcome::Ready {
            user_message_id: u1,
            assistant_message_id: a1,
            run_id: r1,
            ..
        } = dispatch(&db, &KEY, sid, "Current question", true).await
        else {
            panic!("turn 1 must be ready");
        };
        let _lease = claim(&store, sid, &r1, "worker-1").await;

        // While the agent is still starting, a skip-AI message is stored on
        // the same chat. It has no run row and sorts after this turn's user
        // message; neither row is prior history.
        assert!(matches!(
            dispatch_skip_ai(&db, &KEY, sid, "Skipped during startup").await,
            ChatDispatchOutcome::SkippedAi { .. }
        ));
        let stored = chat_service::get_session_messages(&db, &KEY, sid, 100)
            .await
            .expect("stored messages");
        let contents: Vec<&str> = stored.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["", "Current question", "Skipped during startup"],
            "placeholder, this turn's question and the later skip-AI row are stored"
        );
        assert!(stored.iter().any(|m| m.message_id == u1));
        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &a1)
                .await
                .expect("transcript"),
            None,
            "neither this turn's question nor a later skip-AI row is prior history"
        );
    }

    #[tokio::test]
    async fn a_skip_ai_message_stored_before_claim_is_not_prior_history() {
        let db = test_pool().await;
        seed_chat_owner(&db).await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let sid = session_id.as_str();
        let store = ConversationStore::new(&db, &KEY, "user-a", "ws-1");

        let ChatDispatchOutcome::Ready {
            assistant_message_id: a1,
            run_id: r1,
            ..
        } = dispatch(&db, &KEY, sid, "Current question", true).await
        else {
            panic!("turn 1 must be ready");
        };

        // A skip-AI message lands while turn 1 is queued, before the worker
        // claims it. Claim moves the current user row past that skip row, but
        // the skip row was still stored after this turn was submitted and is
        // not prior history.
        assert!(matches!(
            dispatch_skip_ai(&db, &KEY, sid, "Skipped while queued").await,
            ChatDispatchOutcome::SkippedAi { .. }
        ));
        let _lease = claim(&store, sid, &r1, "worker-1").await;
        let stored = chat_service::get_session_messages(&db, &KEY, sid, 100)
            .await
            .expect("stored messages");
        let contents: Vec<&str> = stored.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["", "Skipped while queued", "Current question"],
            "claim moves the current user row after the later skip-AI row"
        );
        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &a1)
                .await
                .expect("transcript"),
            None,
            "a skip-AI row stored after this turn was submitted is not prior history"
        );
    }

    async fn store_message(
        db: &DbPool,
        key: &[u8; 32],
        session_id: &str,
        role: &str,
        content: &str,
        message_id: &str,
    ) {
        chat_service::add_message(
            db,
            key,
            session_id,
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
            MessageStatus::Complete,
        )
        .await
        .expect("store message");
    }

    #[tokio::test]
    async fn legacy_prefixes_are_stripped_blocks_only_rows_skipped_and_corrupt_rows_ignored() {
        let db = test_pool().await;
        seed_chat_owner(&db).await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let sid = session_id.as_str();
        chat_service::create_session_with_id(&db, "user-a", "ws-1", sid, None, "chat", None)
            .await
            .expect("create session");

        // Prior rows: a legacy metadata-prefixed user message, a blocks-only
        // assistant message (empty text, provider blocks present), a corrupt
        // user row encrypted under another key, a normal final answer, and a
        // prior user-only (skip-AI) turn with no run row.
        store_message(
            &db,
            &KEY,
            sid,
            "user",
            "[source: web, user_local_time: 2026-01-01T00:00:00Z] Old question",
            "u-legacy",
        )
        .await;
        insert_message(
            &db,
            &KEY,
            sid,
            &NewMessage {
                role: "assistant",
                content: "",
                metadata: None,
                message_id: Some("a-blocks-only"),
                current_time_user_tz: None,
                message_source: None,
                sent_by_user_id: None,
                tool_call_id: None,
                tool_name: None,
                tool_calls: None,
                status: MessageStatus::Complete,
            },
            Some(&serde_json::json!([{"type": "text", "text": "block body"}])),
        )
        .await
        .expect("store blocks-only assistant row");
        store_message(&db, &WRONG_KEY, sid, "user", "Corrupt question", "u-corrupt").await;
        store_message(&db, &KEY, sid, "assistant", "Old answer", "a-old").await;
        store_message(&db, &KEY, sid, "user", "Earlier skipped", "u-skipped").await;

        // The current turn's run, submitted after those rows existed. It is
        // not claimed here because claim decrypts the stored history itself
        // and refuses the deliberately corrupt unrelated row; the transcript
        // read must still skip that row.
        let ChatDispatchOutcome::Ready {
            assistant_message_id: a1,
            ..
        } = dispatch(&db, &KEY, sid, "Current question", false).await
        else {
            panic!("current turn must be ready");
        };

        assert_eq!(
            build_prior_transcript(&db, &KEY, sid, &a1)
                .await
                .expect("transcript")
                .as_deref(),
            Some(
                "User: Old question\n\n\
                 Assistant: Old answer\n\n\
                 User: Earlier skipped"
            ),
            "legacy prefix stripped, blocks-only and corrupt rows skipped, prior rows kept in order"
        );
    }
}
