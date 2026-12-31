// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared workspace-invitation types.

use serde::{Deserialize, Serialize};

/// What happened when Kyomi tried to email a saved invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvitationEmailOutcome {
    /// The mail server accepted the message.
    Sent,
    /// Email is not set up on this server, so nothing was sent.
    NotConfigured,
    /// The mail server did not accept the message.
    Failed,
    /// The email could not be built or the mail transport was misconfigured,
    /// before the mail server could accept it.
    CouldNotSend,
    /// The mail server did not answer within the send time limit, so the
    /// message may or may not have gone out.
    TimedOut,
}
