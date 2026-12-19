// SPDX-License-Identifier: AGPL-3.0-or-later

//! What an agent's `stopReason` means for the Kyomi run (design §6.3).
//!
//! Pure mapping from the ACP `StopReason` a `session/prompt` answered with to
//! the run's outcome and any note shown after the response. A JSON-RPC error
//! response is not a `stopReason`; [`prompt_error_message`] formats that row
//! of the table.

use agent_client_protocol::v1::schema::StopReason;

/// Note shown after the response when the agent reached its output limit.
pub const MAX_TOKENS_NOTE: &str =
    "The agent stopped: it reached its output limit.";

/// Note shown after the response when the agent reached its step limit.
pub const MAX_TURN_REQUESTS_NOTE: &str =
    "The agent stopped: it reached its step limit.";

/// Note shown after the response when the agent declined to continue.
pub const REFUSAL_NOTE: &str = "The agent declined to continue.";

/// Failure shown when an agent returns `cancelled` without Kyomi having
/// cancelled the turn (§6.3).
pub const STOPPED_WITHOUT_CANCEL_MESSAGE: &str = "The agent stopped the turn.";

/// How a finished `session/prompt` ends the Kyomi run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// The run ends `Completed` and shows the response, followed by `note`
    /// when present.
    Completed { note: Option<&'static str> },
    /// The run ends `Failed` and shows `message` in the error bubble.
    Failed { message: String },
}

/// Map a `session/prompt` `stopReason` to the Kyomi run outcome (§6.3).
///
/// `cancelled` only reaches this mapping when the agent returned it without
/// Kyomi asking: a Kyomi cancel ends the run through the durable store first
/// and the late response is discarded by the turn guard. Here it is a failure
/// with [`STOPPED_WITHOUT_CANCEL_MESSAGE`].
pub fn stop_reason_outcome(stop_reason: StopReason) -> StopOutcome {
    match stop_reason {
        StopReason::EndTurn => StopOutcome::Completed { note: None },
        StopReason::MaxTokens => StopOutcome::Completed {
            note: Some(MAX_TOKENS_NOTE),
        },
        StopReason::MaxTurnRequests => StopOutcome::Completed {
            note: Some(MAX_TURN_REQUESTS_NOTE),
        },
        StopReason::Refusal => StopOutcome::Completed {
            note: Some(REFUSAL_NOTE),
        },
        StopReason::Cancelled => StopOutcome::Failed {
            message: STOPPED_WITHOUT_CANCEL_MESSAGE.to_string(),
        },
        other => {
            let raw = wire_name(other);
            unrecognised_stop_reason(&raw)
        }
    }
}

/// The ACP wire string of a `stopReason`, for `LocalAgentTurnResult.stop_reason`.
pub fn stop_reason_name(stop_reason: StopReason) -> &'static str {
    match stop_reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxTurnRequests => "max_turn_requests",
        StopReason::Refusal => "refusal",
        StopReason::Cancelled => "cancelled",
        other => unrecognised_stop_reason_name(&wire_name(other)),
    }
}

/// The wire value of a stop reason this build's schema does not recognise.
fn wire_name(stop_reason: StopReason) -> String {
    serde_json::to_value(stop_reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{stop_reason:?}"))
}

/// `StopReason` is `#[non_exhaustive]`, so a newer agent or newer schema
/// version could add a variant this build does not know. (With ACP v1's
/// current schema an unknown *wire* string is already rejected during
/// deserialization, so reaching here needs a future schema variant.) Fail
/// closed: log it and fail the run rather than showing a possibly partial
/// answer as a normal completion.
fn unrecognised_stop_reason(raw: &str) -> StopOutcome {
    tracing::error!(
        stop_reason = %raw,
        "unrecognised ACP stop reason; failing the run"
    );
    StopOutcome::Failed {
        message: format!("The agent stopped for an unrecognised reason ({raw})."),
    }
}

/// Name of an unrecognised stop reason kept for `LocalAgentTurnResult`; never
/// treated as a known reason.
fn unrecognised_stop_reason_name(raw: &str) -> &'static str {
    tracing::error!(
        stop_reason = %raw,
        "unrecognised ACP stop reason; storing 'unknown'"
    );
    "unknown"
}

/// The error-bubble message for a JSON-RPC error response to `session/prompt` (§6.3).
pub fn prompt_error_message(agent_name: &str, message: &str) -> String {
    format!("{agent_name} reported an error: {message}")
}

/// The content shown for a completed turn: the response, then the stop note
/// when there is one.
pub fn completed_content(response: &str, note: Option<&str>) -> String {
    match note {
        Some(note) if response.is_empty() => note.to_string(),
        Some(note) => format!("{response}\n\n{note}"),
        None => response.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_test_tracing::capture_tracing;
    use tracing::Level;

    #[test]
    fn end_turn_completes_with_the_response_alone() {
        let outcome = stop_reason_outcome(StopReason::EndTurn);
        assert_eq!(outcome, StopOutcome::Completed { note: None });
        assert_eq!(completed_content("Revenue was $1M.", None), "Revenue was $1M.");
        assert_eq!(stop_reason_name(StopReason::EndTurn), "end_turn");
    }

    #[test]
    fn cancelled_without_kyomi_cancelling_fails_with_the_agent_stopped_message() {
        let outcome = stop_reason_outcome(StopReason::Cancelled);
        assert_eq!(
            outcome,
            StopOutcome::Failed {
                message: "The agent stopped the turn.".to_string()
            }
        );
        assert_eq!(stop_reason_name(StopReason::Cancelled), "cancelled");
    }

    #[test]
    fn max_tokens_completes_with_the_output_limit_note() {
        let outcome = stop_reason_outcome(StopReason::MaxTokens);
        assert_eq!(
            outcome,
            StopOutcome::Completed {
                note: Some("The agent stopped: it reached its output limit.")
            }
        );
        let StopOutcome::Completed { note } = outcome else {
            panic!("max_tokens must complete the run");
        };
        assert_eq!(
            completed_content("Partial answer", note),
            "Partial answer\n\nThe agent stopped: it reached its output limit."
        );
        assert_eq!(stop_reason_name(StopReason::MaxTokens), "max_tokens");
    }

    #[test]
    fn max_turn_requests_completes_with_the_step_limit_note() {
        let outcome = stop_reason_outcome(StopReason::MaxTurnRequests);
        assert_eq!(
            outcome,
            StopOutcome::Completed {
                note: Some("The agent stopped: it reached its step limit.")
            }
        );
        assert_eq!(
            stop_reason_name(StopReason::MaxTurnRequests),
            "max_turn_requests"
        );
    }

    #[test]
    fn refusal_completes_with_the_declined_note() {
        let outcome = stop_reason_outcome(StopReason::Refusal);
        assert_eq!(
            outcome,
            StopOutcome::Completed {
                note: Some("The agent declined to continue.")
            }
        );
        assert_eq!(stop_reason_name(StopReason::Refusal), "refusal");
    }

    #[test]
    fn an_error_response_formats_with_the_agent_name_and_message() {
        assert_eq!(
            prompt_error_message("OpenCode", "model overloaded"),
            "OpenCode reported an error: model overloaded"
        );
    }

    #[test]
    fn a_stop_note_stands_alone_when_there_were_no_response_text() {
        assert_eq!(
            completed_content("", Some(REFUSAL_NOTE)),
            "The agent declined to continue."
        );
    }

    #[test]
    fn an_unrecognised_stop_reason_fails_closed_and_logs_the_raw_reason() {
        let logs = capture_tracing();
        let outcome = unrecognised_stop_reason("future_reason");
        assert_eq!(
            outcome,
            StopOutcome::Failed {
                message: "The agent stopped for an unrecognised reason (future_reason)."
                    .to_string()
            }
        );
        assert!(
            logs.has_message_containing(Level::ERROR, "future_reason"),
            "the raw stop reason must be logged at error: {:#?}",
            logs.events()
        );
        assert_eq!(unrecognised_stop_reason_name("future_reason"), "unknown");
    }

    #[test]
    fn the_v1_schema_rejects_an_unknown_stop_reason_wire_string() {
        // Current ACP v1 schema has no catch-all `serde(other)` variant, so a
        // future wire string fails at decode (the prompt path surfaces it as an
        // error) instead of reaching `stop_reason_outcome`. The fail-closed
        // fallback above is for a future schema variant that does deserialize.
        let decoded: Result<StopReason, _> =
            serde_json::from_str("\"future_reason\"");
        assert!(decoded.is_err());
    }
}
