// SPDX-License-Identifier: AGPL-3.0-or-later

//! Workspace models — maps to `workspaces` and `workspace_users` tables.
//!
//! Used by the auth middleware for workspace context enrichment,
//! and by the capability service for feature gating.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::enums::{SubscriptionStatus, SubscriptionTier, WorkspaceRole, WorkspaceStatus};

/// Workspace record — full model matching the Python SQLAlchemy schema.
///
/// All optional fields correspond to nullable DB columns. Fields with
/// `#[sqlx(default)]` handle NULL from old rows where the column has a
/// server default but may contain NULL for pre-existing data.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct Workspace {
    // ── Core identity ───────────────────────────────────────────────
    /// Primary key.
    pub workspace_id: String,

    /// Display name.
    pub name: Option<String>,

    /// Domain.
    pub domain: Option<String>,

    /// Status: trial, active, suspended.
    pub status: WorkspaceStatus,

    /// Admin contact email.
    pub admin_email: Option<String>,

    /// Owner user ID.
    pub owner_user_id: String,

    // ── Subscription ────────────────────────────────────────────────
    /// Subscription tier: free, basic, starter, pro, team, enterprise.
    pub subscription_tier: SubscriptionTier,

    /// Subscription status: trialing, active, past_due, cancelled.
    pub subscription_status: SubscriptionStatus,

    /// Billing cycle: "annual", "monthly", or NULL for free.
    pub billing_cycle: Option<String>,

    /// Subscription period start (from Stripe).
    pub subscription_period_start: Option<DateTime<Utc>>,

    /// Subscription period end (from Stripe).
    pub subscription_period_end: Option<DateTime<Utc>>,

    /// Trial expiration timestamp.
    pub trial_ends_at: Option<DateTime<Utc>>,

    // ── AI credits ──────────────────────────────────────────────────
    /// Accumulated AI credit usage in USD for the current billing period.
    /// DB column is Float (f64). Default 0.0.
    #[sqlx(default)]
    pub ai_credits_used_usd: f64,

    // ── Bundle balances ────────────────────────────────────────────
    /// Purchased AI token bundle balance in USD. Non-expiring.
    /// Deducted as AI features are used. 0.0 = no purchased credits.
    #[sqlx(default)]
    pub ai_bundle_balance_usd: f64,

    /// Purchased analytics event bundle balance. Non-expiring.
    /// Additional events beyond the included 100K/month.
    #[sqlx(default)]
    pub analytics_bundle_events: i64,

    // ── User limits ─────────────────────────────────────────────────
    /// Maximum users allowed in this workspace. NULL means unlimited (999_999).
    pub user_limit: Option<i32>,

    // ── Stripe integration ──────────────────────────────────────────
    pub stripe_customer_id: Option<String>,
    pub stripe_subscription_id: Option<String>,

    // ── Settings ───────────────────────────────────────────────────
    /// JSON settings blob (WorkspaceSettings in Python).
    pub settings: Option<serde_json::Value>,

    // ── Catalog ─────────────────────────────────────────────────────
    /// Last time the schema catalog was refreshed.
    pub last_catalog_refresh: Option<DateTime<Utc>>,

    /// Guided desktop setup state: `{"completed": bool, "dismissed": bool}`.
    /// Checklist item status is derived from real state, not stored here.
    #[sqlx(default)]
    pub setup_state: Option<serde_json::Value>,

    /// JSON array of indexed BigQuery projects.
    pub catalog_indexed_projects: Option<serde_json::Value>,

    // ── Timestamps ──────────────────────────────────────────────────
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Workspace-User membership record.
///
/// Maps to the `workspace_users` table.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct WorkspaceUser {
    /// Auto-increment primary key.
    pub id: i32,

    /// Workspace ID.
    pub workspace_id: String,

    /// User ID.
    pub user_id: String,

    /// Role: workspace_admin, user, viewer.
    pub role: WorkspaceRole,

    /// Whether this membership is active.
    pub active: bool,

    /// When membership was created.
    pub created_at: DateTime<Utc>,

    /// Last time the user was active in this workspace.
    pub last_active: Option<DateTime<Utc>>,

    /// Flexible JSON metadata.
    pub extra_metadata: Option<serde_json::Value>,
}


/// Guided desktop setup state stored in `workspaces.setup_state`.
///
/// Only the two user choices are persisted: whether the checklist was
/// completed by a successful Try-it answer, and whether it was dismissed.
/// Item status is derived from real state on every load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceSetupState {
    pub completed: bool,
    pub dismissed: bool,
}

impl WorkspaceSetupState {
    /// Parse the stored JSON object. Missing, null and malformed values read as
    /// the default (neither flag set) rather than failing a page load.
    pub fn from_value(value: Option<&serde_json::Value>) -> Self {
        let Some(object) = value.and_then(|v| v.as_object()) else {
            return Self::default();
        };
        Self {
            completed: object
                .get("completed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            dismissed: object
                .get("dismissed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }
    }

    pub fn to_value(self) -> serde_json::Value {
        serde_json::json!({
            "completed": self.completed,
            "dismissed": self.dismissed,
        })
    }

    /// Whether `/` should stay on the setup checklist. Only personal mode
    /// redirects, and only until one of the two choices is made.
    pub fn requires_setup_redirect(self) -> bool {
        !self.completed && !self.dismissed
    }
}

#[cfg(test)]
mod setup_state_model_tests {
    use super::WorkspaceSetupState;
    use serde_json::json;

    #[test]
    fn setup_state_parses_missing_and_malformed_values_as_default() {
        for value in [None, Some(json!(null)), Some(json!("bad")), Some(json!({}))] {
            let state = WorkspaceSetupState::from_value(value.as_ref());
            assert!(!state.completed && !state.dismissed);
            assert!(state.requires_setup_redirect());
        }
    }

    #[test]
    fn setup_state_round_trips_completed_and_dismissed() {
        let state = WorkspaceSetupState {
            completed: true,
            dismissed: false,
        };
        let value = state.to_value();
        assert_eq!(value, json!({"completed": true, "dismissed": false}));
        assert_eq!(WorkspaceSetupState::from_value(Some(&value)), state);
        assert!(!state.requires_setup_redirect());
        let dismissed = WorkspaceSetupState {
            completed: false,
            dismissed: true,
        };
        assert!(!dismissed.requires_setup_redirect());
    }
}
