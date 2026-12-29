// SPDX-License-Identifier: AGPL-3.0-or-later

//! Capability service — a workspace's subscription, billing and AI credit state.
//!
//! This is the single source of truth for those, in SaaS and self-hosted mode.
//! No feature depends on the plan or the edition: what a lapsed Cloud
//! workspace may not use is decided by [`billing_gate_blocks`].
//!
//! ## Phase 4 simplifications
//!
//! - No `BillingService` integration — uses `workspace.ai_credits_used_usd`
//!   directly with hardcoded credit budgets.

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::enums::{SubscriptionStatus, SubscriptionTier};
use crate::models::Workspace;

/// Effective "no limit" seat cap. Workspaces are never capped on member count —
/// billing is per active user, so the cap is always unlimited. Used as the
/// default anywhere a workspace's `user_limit` is unset.
pub const UNLIMITED_USER_LIMIT: i32 = 999_999;

/// Included analytics events per month for all Cloud subscribers.
pub const ANALYTICS_EVENTS_INCLUDED: u64 = 100_000;

// ─── Public types ────────────────────────────────────────────────────────────

/// Full capabilities response.
#[derive(Debug, Serialize)]
pub struct Capabilities {
    // Subscription info
    pub subscription_tier: SubscriptionTier,
    pub subscription_status: SubscriptionStatus,
    /// Whether Stripe billing is available (SaaS mode only, false for self-hosted).
    pub billing_enabled: bool,
    pub credits_remaining: f64,
    pub credits_limit: f64,
    pub credits_exhausted: bool,

    // AI chat (gated by credits_exhausted)
    pub ai_chat_enabled: bool,
}

/// Credit usage information for a workspace.
#[derive(Debug, Serialize)]
pub struct CapabilityCredits {
    pub limit_usd: f64,
    pub used_usd: f64,
    pub remaining_usd: f64,
    pub exhausted: bool,
    pub percentage_used: f64,
}

// ─── Tier helpers ────────────────────────────────────────────────────────────

/// Get the effective subscription tier for a workspace.
///
/// - Checks for a developer override in `workspace.settings.custom_settings.subscription_tier`.
/// - Maps legacy `"regular"` to `Pro` for backward compatibility.
pub fn get_subscription_tier(workspace: &Workspace) -> SubscriptionTier {
    // Check for explicit tier override in settings.custom_settings
    if let Some(ref settings) = workspace.settings
        && let Some(custom) = settings.get("custom_settings")
        && let Some(tier_val) = custom.get("subscription_tier")
        && let Some(tier_str) = tier_val.as_str()
        && let Some(tier) = parse_tier(tier_str)
    {
        return tier;
    }

    // Use the DB field directly — it's already a SubscriptionTier enum
    workspace.subscription_tier
}

/// Parse a tier string, mapping legacy names to enum variants.
fn parse_tier(s: &str) -> Option<SubscriptionTier> {
    match s {
        "free" => Some(SubscriptionTier::Free),
        "basic" => Some(SubscriptionTier::Basic),
        "starter" => Some(SubscriptionTier::Starter),
        "pro" | "regular" => Some(SubscriptionTier::Pro),
        "team" => Some(SubscriptionTier::Team),
        "enterprise" => Some(SubscriptionTier::Enterprise),
        "cloud" => Some(SubscriptionTier::Cloud),
        _ => None,
    }
}

/// Get the monthly AI credit budget in USD.
///
/// Cloud plan — budget scales with workspace size: `per_user_rate × user_count`.
/// Defaults to a single-user budget when `user_count` is `None` or zero.
pub fn get_credits_limit(tier: SubscriptionTier, user_count: Option<i32>) -> f64 {
    let _ = tier;
    let cfg = &crate::ai_budget::CONFIG;
    cfg.per_user * user_count.unwrap_or(1).max(1) as f64
}

/// Compute credit usage info from `workspace.ai_credits_used_usd`.
///
/// **Fallback path**: Uses the workspace's cached `ai_credits_used_usd` field
/// directly. For accurate billing-period-aware usage, call
/// `BillingService::calculate_credits_info()` and pass the result to
/// `compute_capabilities_with_credits()`.
pub fn get_credits_info(workspace: &Workspace, tier: SubscriptionTier) -> CapabilityCredits {
    // Fallback: no DB access to query active user count, so default to single-user
    // budget as a conservative lower bound. For the accurate multi-user budget,
    // callers should use BillingService::calculate_credits_info().
    let limit = get_credits_limit(tier, None) + workspace.ai_bundle_balance_usd;
    let used = workspace.ai_credits_used_usd;
    let remaining = (limit - used).max(0.0);
    let exhausted = limit == 0.0 || used >= limit;
    let percentage_used = if limit > 0.0 {
        ((used / limit) * 100.0).min(100.0)
    } else {
        0.0 // No budget and no bundles — show 0% (not 100%)
    };

    CapabilityCredits {
        limit_usd: limit,
        used_usd: used,
        remaining_usd: remaining,
        exhausted,
        percentage_used,
    }
}

// ─── Billing lapse predicate ────────────────────────────────────────────────

/// The ONE definition of "this SaaS workspace must pay before continuing to
/// use the app."
///
/// **SaaS workspaces only.** Self-hosted / personal-mode callers use
/// [`compute_capabilities_self_hosted`] and never call this — that mode has
/// no billing at all, mirroring the existing `compute_capabilities` vs.
/// `compute_capabilities_self_hosted` split above: callers pick the function
/// for their deployment mode, they don't branch inside one function. This
/// predicate does not itself gate anything yet — no caller is wired up in
/// this change; follow-up work (server-side 402 enforcement, then a paywall)
/// consumes it.
///
/// - `PastDue` → always lapsed: Stripe has already determined this
///   workspace isn't paid up.
/// - `Cancelled` **with** a live Stripe subscription (`stripe_subscription_id`
///   is `Some`) **and** `subscription_period_end` in the future → **not**
///   lapsed. This is a *scheduled* cancellation: the user cancelled but
///   Stripe (and our billing page's "you'll retain access until the end of
///   your billing period" copy) keeps them paid up through the period they
///   already paid for. `StripeService::parse_subscription_data`
///   (`kyomi-auth/src/stripe_service.rs`) writes `status = "cancelled"` the
///   instant `cancel_at_period_end` is set — well before Stripe's own status
///   moves — but in that same call it also sets `period_end` from the
///   subscription item's `current_period_end` and keeps
///   `stripe_subscription_id` populated, so a scheduled-cancellation row
///   always carries both. `handle_subscription_deleted`
///   (`apps/server/src/routes/billing.rs`) is the only writer that clears
///   both fields to `NULL` when Stripe actually deletes the subscription —
///   so "sub id present + period end present and future" reliably
///   distinguishes "cancellation is scheduled" from "subscription is gone".
/// - Every other `Cancelled` row is lapsed: no Stripe subscription id (never
///   scheduled, or Stripe already deleted it), or the period end has passed,
///   or `subscription_period_end` is `None`. The `None` case deliberately
///   reads as lapsed rather than permissive: unlike `Trialing`'s
///   `trial_ends_at` (see below), a scheduled cancellation's `period_end` is
///   not optional at the writer — `parse_subscription_data` always populates
///   it from Stripe's `current_period_end` whenever `cancel_at_period_end` is
///   set, so a `Cancelled` row with `stripe_subscription_id` set but no
///   `period_end` gives no evidence of any paid-up time remaining and there
///   is nothing to honour.
/// - `Trialing` **with** a Stripe subscription (`stripe_subscription_id` is
///   `Some`) → **never** lapsed via this predicate, even if `trial_ends_at`
///   itself is in the past. Once Stripe's own trial ends it moves the
///   subscription to `active` (see the corrected comment on the client-side
///   gate in `kyomi-ui/src/components/layout.rs`), so Stripe — not our
///   locally cached `trial_ends_at` — governs this case, and this predicate
///   must not race ahead of Stripe's webhook-driven status update.
/// - `Trialing` **without** a Stripe subscription → this is the app-managed
///   fallback trial written by `user_service::create_workspace_for_user`
///   when Stripe customer/subscription creation failed at signup (nothing
///   else in this codebase sets `subscription_status = 'trialing'`). Lapsed
///   once `trial_ends_at` is in the past.
///   - If `trial_ends_at` is `None`: **not** lapsed. Today's only writer of
///     `trialing` status always sets `trial_ends_at` in the same insert, so
///     a `None` here can only come from a row this predicate's author never
///     saw — a legacy/manually-created workspace, or a future writer that
///     didn't set a trial length. Reading "no trial end configured" as "pay
///     now" would lock out exactly the rows that legitimately don't have an
///     expiry, which is worse than the alternative: an operator who *does*
///     intend a no-Stripe trial to expire has an explicit, checkable
///     `trial_ends_at` available to set. This predicate stays permissive
///     until that signal is actually present, rather than inferring intent
///     from its absence.
/// - `Active` → never lapsed.
///
/// Defined as `billing_lapse_reason(workspace, now).is_some()` (KYO-806) —
/// see that function for the typed reason behind each lapsed case. Kept as
/// its own named predicate (rather than inlining `.is_some()` at every call
/// site) because most callers only need the boolean and `bool` reads better
/// than `Option<_>.is_some()` at those sites.
pub fn is_billing_lapsed(workspace: &Workspace, now: DateTime<Utc>) -> bool {
    billing_lapse_reason(workspace, now).is_some()
}

/// The typed reason `workspace`'s billing is currently lapsed, or `None` if
/// it isn't (KYO-806).
///
/// This is the ONE implementation of the lapsed rule — [`is_billing_lapsed`]
/// is defined in terms of this function's `.is_some()`, never the reverse
/// and never a second, independent match. See [`is_billing_lapsed`]'s doc
/// comment (reproduced here only where the reason mapping needs its own
/// note) for the full reasoning behind each branch:
/// - `PastDue` → [`kyomi_types::BillingLapseReason::PaymentFailed`].
/// - `Cancelled`, unless it's a scheduled cancellation still inside its
///   paid-up grace period → [`kyomi_types::BillingLapseReason::SubscriptionEnded`].
/// - `Trialing` with no live Stripe subscription and an expired
///   `trial_ends_at` → [`kyomi_types::BillingLapseReason::TrialEnded`].
/// - Everything else (including `Active`, and every "not actually lapsed"
///   sub-case of `Cancelled`/`Trialing` documented on [`is_billing_lapsed`])
///   → `None`.
pub fn billing_lapse_reason(
    workspace: &Workspace,
    now: DateTime<Utc>,
) -> Option<kyomi_types::BillingLapseReason> {
    use kyomi_types::BillingLapseReason;

    match workspace.subscription_status {
        SubscriptionStatus::PastDue => Some(BillingLapseReason::PaymentFailed),
        SubscriptionStatus::Cancelled => {
            let scheduled_cancellation = workspace.stripe_subscription_id.is_some()
                && workspace
                    .subscription_period_end
                    .is_some_and(|period_end| period_end > now);
            if scheduled_cancellation {
                None
            } else {
                Some(BillingLapseReason::SubscriptionEnded)
            }
        }
        SubscriptionStatus::Active => None,
        SubscriptionStatus::Trialing => {
            let expired_no_stripe_trial = workspace.stripe_subscription_id.is_none()
                && workspace.trial_ends_at.is_some_and(|trial_ends_at| trial_ends_at < now);
            if expired_no_stripe_trial {
                Some(BillingLapseReason::TrialEnded)
            } else {
                None
            }
        }
    }
}

/// Whether the billing gate blocks `workspace` from being served right now.
///
/// The single function every enforcement point (the `AuthUser` axum
/// extractor, the WebSocket sync handlers, the watch scheduler, the catalog
/// scheduler) calls — combining "does this deployment mode enforce billing
/// at all" with [`is_billing_lapsed`] in one place so none of those callers
/// can drift from each other or re-derive either half independently
/// (KYO-805).
///
/// `self_hosted` must come from `kyomi_core::Config::self_hosted`, which is
/// `true` for **both** `KyomiMode::SelfHosted` and `KyomiMode::Personal`
/// (see `Config::self_hosted`'s doc comment) — neither deployment mode has
/// billing, so this always returns `false` for them regardless of whatever
/// `subscription_status` happens to be sitting in the row.
pub fn billing_gate_blocks(workspace: &Workspace, self_hosted: bool, now: DateTime<Utc>) -> bool {
    !self_hosted && is_billing_lapsed(workspace, now)
}

// ─── Main entry point ────────────────────────────────────────────────────────

/// Compute the full capabilities for a workspace.
pub fn compute_capabilities(workspace: &Workspace) -> Capabilities {
    let credits = get_credits_info(workspace, get_subscription_tier(workspace));
    compute_capabilities_with_credits(workspace, &credits)
}

/// Compute the full capabilities for a workspace using externally-provided
/// credits information from `BillingService`.
///
/// This is the **preferred** entry point when a database connection is available.
/// Callers should:
/// 1. Call `BillingService::calculate_credits_info()` to get real usage data
/// 2. Convert the result to `CapabilityCredits`
/// 3. Pass it here
pub fn compute_capabilities_with_credits(
    workspace: &Workspace,
    credits: &CapabilityCredits,
) -> Capabilities {
    Capabilities {
        subscription_tier: get_subscription_tier(workspace),
        subscription_status: workspace.subscription_status,
        billing_enabled: true, // SaaS mode — Stripe billing available
        credits_remaining: credits.remaining_usd,
        credits_limit: credits.limit_usd,
        credits_exhausted: credits.exhausted,
        ai_chat_enabled: !credits.exhausted,
    }
}

/// Compute capabilities for self-hosted mode.
///
/// Self-hosted users pay their own LLM provider directly, so there are no
/// credit budgets and no billing.
pub fn compute_capabilities_self_hosted() -> Capabilities {
    Capabilities {
        subscription_tier: SubscriptionTier::Enterprise,
        subscription_status: SubscriptionStatus::Active,
        billing_enabled: false,
        credits_remaining: 999_999.0,
        credits_limit: 999_999.0,
        credits_exhausted: false,
        ai_chat_enabled: true,
    }
}

/// Capabilities for a SaaS user without a workspace: billing is available and
/// there are no AI credits. Never substitute
/// [`compute_capabilities_self_hosted`] here, which has unlimited credits.
pub fn compute_capabilities_free_tier() -> Capabilities {
    Capabilities {
        subscription_tier: SubscriptionTier::Free,
        subscription_status: SubscriptionStatus::Active,
        billing_enabled: true,
        credits_remaining: 0.0,
        credits_limit: 0.0,
        credits_exhausted: true,
        ai_chat_enabled: false,
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enums::WorkspaceStatus;
    use chrono::Utc;

    /// Helper to create a minimal Workspace for testing.
    fn test_workspace(tier: SubscriptionTier, credits_used: f64) -> Workspace {
        Workspace {
            workspace_id: "ws-test".to_string(),
            name: Some("Test Workspace".to_string()),
            domain: None,
            status: WorkspaceStatus::Active,
            admin_email: Some("admin@test.com".to_string()),
            owner_user_id: "user-test".to_string(),
            subscription_tier: tier,
            subscription_status: SubscriptionStatus::Active,
            billing_cycle: None,
            subscription_period_start: None,
            subscription_period_end: None,
            trial_ends_at: None,
            ai_credits_used_usd: credits_used,
            ai_bundle_balance_usd: 0.0,
            analytics_bundle_events: 0,
            user_limit: None,
            stripe_customer_id: None,
            stripe_subscription_id: None,
            settings: None,
            last_catalog_refresh: None,
            setup_state: None,
            catalog_indexed_projects: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn test_get_subscription_tier_basic() {
        let ws = test_workspace(SubscriptionTier::Pro, 0.0);
        assert_eq!(get_subscription_tier(&ws), SubscriptionTier::Pro);
    }

    #[test]
    fn test_get_subscription_tier_override() {
        let mut ws = test_workspace(SubscriptionTier::Free, 0.0);
        ws.settings = Some(serde_json::json!({
            "custom_settings": {
                "subscription_tier": "enterprise"
            }
        }));
        assert_eq!(get_subscription_tier(&ws), SubscriptionTier::Enterprise);
    }

    #[test]
    fn test_get_subscription_tier_override_regular() {
        let mut ws = test_workspace(SubscriptionTier::Free, 0.0);
        ws.settings = Some(serde_json::json!({
            "custom_settings": {
                "subscription_tier": "regular"
            }
        }));
        assert_eq!(get_subscription_tier(&ws), SubscriptionTier::Pro);
    }

    #[test]
    fn test_credits_limit_cloud_plan() {
        use SubscriptionTier::*;
        // None and Some(1) both mean single-user budget — they must be equal.
        let single_user = get_credits_limit(Free, None);
        assert!((get_credits_limit(Free, Some(1)) - single_user).abs() < f64::EPSILON);

        // All tiers with the same user_count return the same budget.
        assert!((get_credits_limit(Basic, None) - single_user).abs() < f64::EPSILON);
        assert!((get_credits_limit(Starter, None) - single_user).abs() < f64::EPSILON);
        assert!((get_credits_limit(Pro, None) - single_user).abs() < f64::EPSILON);
        assert!((get_credits_limit(Team, None) - single_user).abs() < f64::EPSILON);
        assert!((get_credits_limit(Enterprise, None) - single_user).abs() < f64::EPSILON);

        // Budget scales with user count: 5 users = 5× single-user budget.
        let five_users = get_credits_limit(Free, Some(5));
        assert!((five_users - single_user * 5.0).abs() < f64::EPSILON);
        assert!((get_credits_limit(Team, Some(5)) - five_users).abs() < f64::EPSILON);

        // Budget scales with user count: 20 users = 20× single-user budget.
        let twenty_users = get_credits_limit(Free, Some(20));
        assert!((twenty_users - single_user * 20.0).abs() < f64::EPSILON);
        assert!((get_credits_limit(Team, Some(20)) - twenty_users).abs() < f64::EPSILON);
    }

    #[test]
    fn test_credits_info_not_exhausted() {
        // Use compute_capabilities_with_credits to provide explicit budget values,
        // independent of env-var-driven tier budgets.
        let ws = test_workspace(SubscriptionTier::Pro, 3.0);
        let credits = CapabilityCredits {
            limit_usd: 9.0,
            used_usd: 3.0,
            remaining_usd: 6.0,
            exhausted: false,
            percentage_used: 33.333333333333336,
        };
        let caps = compute_capabilities_with_credits(&ws, &credits);
        assert!(!caps.credits_exhausted);
        assert!(caps.ai_chat_enabled);
        assert!((caps.credits_remaining - 6.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_credits_info_exhausted() {
        // Single-user workspace budget = per_user_rate × 1. Spend more than
        // the budget to verify exhaustion. Use a value well above $5 so this
        // test stays valid across reasonable per_user_rate changes.
        let per_user_rate = crate::ai_budget::CONFIG.per_user;
        let over_budget = per_user_rate * 2.0; // 2× single-user rate — definitely exhausted
        let ws = test_workspace(SubscriptionTier::Free, over_budget);
        let info = get_credits_info(&ws, SubscriptionTier::Free);
        assert!(info.exhausted);
        assert!((info.remaining_usd - 0.0).abs() < f64::EPSILON);
        assert!((info.percentage_used - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_compute_capabilities_credits_exhausted() {
        let ws = test_workspace(SubscriptionTier::Pro, 10.0);
        let caps = compute_capabilities(&ws);

        assert!(caps.credits_exhausted);
        assert!(!caps.ai_chat_enabled);
    }

    /// No plan or edition flag: the response is subscription, billing and
    /// credit state only.
    #[test]
    fn capabilities_carry_no_feature_flags() {
        let ws = test_workspace(SubscriptionTier::Free, 0.0);
        for caps in [
            compute_capabilities(&ws),
            compute_capabilities_self_hosted(),
            compute_capabilities_free_tier(),
        ] {
            let json = serde_json::to_value(&caps).unwrap();
            let mut keys: Vec<&str> = json.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "ai_chat_enabled",
                    "billing_enabled",
                    "credits_exhausted",
                    "credits_limit",
                    "credits_remaining",
                    "subscription_status",
                    "subscription_tier",
                ]
            );
        }
    }

    #[test]
    fn test_compute_capabilities_with_credits() {
        let ws = test_workspace(SubscriptionTier::Pro, 0.0);
        let credits = CapabilityCredits {
            limit_usd: 9.0,
            used_usd: 4.5,
            remaining_usd: 4.5,
            exhausted: false,
            percentage_used: 50.0,
        };
        let caps = compute_capabilities_with_credits(&ws, &credits);

        assert_eq!(caps.subscription_tier, SubscriptionTier::Pro);
        assert!(caps.ai_chat_enabled);
        assert!(!caps.credits_exhausted);
        assert!((caps.credits_remaining - 4.5).abs() < f64::EPSILON);
        assert!((caps.credits_limit - 9.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_compute_capabilities_with_credits_exhausted() {
        let ws = test_workspace(SubscriptionTier::Pro, 0.0);
        let credits = CapabilityCredits {
            limit_usd: 9.0,
            used_usd: 9.5,
            remaining_usd: 0.0,
            exhausted: true,
            percentage_used: 100.0,
        };
        let caps = compute_capabilities_with_credits(&ws, &credits);

        assert!(caps.credits_exhausted);
        assert!(!caps.ai_chat_enabled);
    }

    #[test]
    fn test_compute_capabilities_self_hosted() {
        let caps = compute_capabilities_self_hosted();
        assert_eq!(caps.subscription_status, SubscriptionStatus::Active);
        assert!(!caps.billing_enabled);
        assert!(!caps.credits_exhausted);
        assert!(caps.ai_chat_enabled);
    }

    #[test]
    fn a_user_without_a_workspace_has_no_ai_credits() {
        let caps = compute_capabilities_free_tier();
        assert!(caps.billing_enabled);
        assert!(caps.credits_exhausted);
        assert!(!caps.ai_chat_enabled);
    }

    // ─── is_billing_lapsed ───────────────────────────────────────────────

    #[test]
    fn past_due_is_lapsed() {
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::PastDue;
        assert!(is_billing_lapsed(&ws, Utc::now()));
    }

    #[test]
    fn cancelled_scheduled_with_future_period_end_is_not_lapsed() {
        // Scheduled cancellation (cancel_at_period_end): stripe_subscription_id
        // still set, subscription_period_end still in the future. This is the
        // exact KYO-811 case — the user cancelled but is still inside the
        // period they already paid for.
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = Some(now + chrono::Duration::days(5));
        assert!(!is_billing_lapsed(&ws, now));
    }

    #[test]
    fn cancelled_scheduled_with_past_period_end_is_lapsed() {
        // Same shape as the scheduled-cancellation case above, but the paid
        // period has actually elapsed — must be lapsed.
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = Some(now - chrono::Duration::days(1));
        assert!(is_billing_lapsed(&ws, now));
    }

    #[test]
    fn cancelled_no_sub_with_future_period_end_is_lapsed() {
        // Proves stripe_subscription_id is load-bearing, not just
        // period_end: a future period_end alone (e.g. a stale value left
        // over from before Stripe deleted the subscription) must not be
        // enough to avoid the gate once the subscription id itself is gone.
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = None;
        ws.subscription_period_end = Some(now + chrono::Duration::days(5));
        assert!(is_billing_lapsed(&ws, now));
    }

    #[test]
    fn cancelled_sub_with_no_period_end_is_lapsed() {
        // subscription_period_end = None with a live sub id: parse_subscription_data
        // always sets period_end from Stripe's current_period_end whenever
        // cancel_at_period_end is set, so a Cancelled row with a sub id but no
        // period_end gives no evidence of paid-up time remaining — there is
        // nothing to honour, so this reads as lapsed (see the doc comment
        // above for the full justification).
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = None;
        assert!(is_billing_lapsed(&ws, now));
    }

    #[test]
    fn cancelled_scheduled_with_period_end_exactly_now_is_lapsed() {
        // Boundary: period_end == now is not "> now", so this must be
        // lapsed, not the last instant of grace.
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = Some(now);
        assert!(is_billing_lapsed(&ws, now));
    }

    #[test]
    fn active_is_never_lapsed() {
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Active;
        // Active with no Stripe subscription and a long-past trial_ends_at
        // (stale/irrelevant field on an already-paying workspace) must still
        // read as not lapsed — Active never depends on trial_ends_at.
        ws.stripe_subscription_id = None;
        ws.trial_ends_at = Some(Utc::now() - chrono::Duration::days(400));
        assert!(!is_billing_lapsed(&ws, Utc::now()));
    }

    #[test]
    fn trialing_no_sub_expired_trial_is_lapsed() {
        // The no-Stripe signup fallback (user_service::create_workspace_for_user
        // when Stripe customer/subscription creation failed): trialing status,
        // no stripe_subscription_id, trial_ends_at in the past. This is the
        // exact "trial never expires" defect KYO-804 fixes.
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = None;
        ws.trial_ends_at = Some(Utc::now() - chrono::Duration::days(1));
        assert!(is_billing_lapsed(&ws, Utc::now()));
    }

    #[test]
    fn trialing_no_sub_not_yet_expired_is_not_lapsed() {
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = None;
        ws.trial_ends_at = Some(Utc::now() + chrono::Duration::days(1));
        assert!(!is_billing_lapsed(&ws, Utc::now()));
    }

    #[test]
    fn trialing_with_sub_expired_trial_is_not_lapsed() {
        // The case that separates "Stripe governs" from a naive
        // "just check trial_ends_at" implementation: a real Stripe
        // subscription is attached, and our cached trial_ends_at is in the
        // past, but Stripe (not us) owns this trial's lifecycle — Stripe
        // moves it to `active` on trial end, and our webhook handler hasn't
        // necessarily caught up yet. Must NOT be lapsed.
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.trial_ends_at = Some(Utc::now() - chrono::Duration::days(1));
        assert!(!is_billing_lapsed(&ws, Utc::now()));
    }

    #[test]
    fn trialing_no_sub_no_trial_end_is_not_lapsed() {
        // trial_ends_at == None decision (see the doc comment on
        // is_billing_lapsed): a trialing, no-Stripe-subscription workspace
        // with no trial_ends_at at all must NOT be treated as lapsed —
        // absence of a configured expiry is not itself a "must pay" signal,
        // and today's only writer of `trialing` always sets trial_ends_at,
        // so a None here can only be a row this predicate's author never
        // anticipated (legacy/manual). Failing open here, rather than
        // locking such a workspace out, is the deliberate choice.
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = None;
        ws.trial_ends_at = None;
        assert!(!is_billing_lapsed(&ws, Utc::now()));
    }

    // ─── billing_lapse_reason (KYO-806) ────────────────────────────────
    //
    // is_billing_lapsed is now `billing_lapse_reason(..).is_some()`, so its
    // tests above already cover the lapsed/not-lapsed boundary. These tests
    // cover the one thing they can't: which reason each lapsed case maps to.

    use kyomi_types::BillingLapseReason;

    #[test]
    fn billing_lapse_reason_past_due_is_payment_failed() {
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::PastDue;
        assert_eq!(
            billing_lapse_reason(&ws, Utc::now()),
            Some(BillingLapseReason::PaymentFailed)
        );
    }

    #[test]
    fn billing_lapse_reason_cancelled_not_scheduled_is_subscription_ended() {
        let ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        let mut ws = ws;
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = None;
        assert_eq!(
            billing_lapse_reason(&ws, Utc::now()),
            Some(BillingLapseReason::SubscriptionEnded)
        );
    }

    #[test]
    fn billing_lapse_reason_cancelled_scheduled_grace_period_is_none() {
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = Some(now + chrono::Duration::days(5));
        assert_eq!(billing_lapse_reason(&ws, now), None);
    }

    #[test]
    fn billing_lapse_reason_trialing_no_sub_expired_is_trial_ended() {
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = None;
        ws.trial_ends_at = Some(now - chrono::Duration::days(1));
        assert_eq!(
            billing_lapse_reason(&ws, now),
            Some(BillingLapseReason::TrialEnded)
        );
    }

    #[test]
    fn billing_lapse_reason_active_is_none() {
        let ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        assert_eq!(billing_lapse_reason(&ws, Utc::now()), None);
    }

    #[test]
    fn billing_lapse_reason_trialing_with_sub_is_none_even_if_trial_end_passed() {
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Trialing;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.trial_ends_at = Some(now - chrono::Duration::days(1));
        assert_eq!(billing_lapse_reason(&ws, now), None);
    }

    // ─── billing_gate_blocks ────────────────────────────────────────────

    #[test]
    fn billing_gate_blocks_lapsed_saas_workspace() {
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::PastDue;
        assert!(billing_gate_blocks(&ws, false, Utc::now()));
    }

    #[test]
    fn billing_gate_blocks_never_blocks_self_hosted_even_when_past_due() {
        // self_hosted=true must short-circuit regardless of subscription
        // status — self-hosted/personal deployments have no billing at all,
        // so a stray past_due row (e.g. leftover test data, a manually
        // edited row) must never gate them.
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::PastDue;
        assert!(!billing_gate_blocks(&ws, true, Utc::now()));
    }

    #[test]
    fn billing_gate_blocks_does_not_block_active_saas_workspace() {
        let ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        assert!(!billing_gate_blocks(&ws, false, Utc::now()));
    }

    #[test]
    fn billing_gate_blocks_does_not_block_scheduled_cancellation_in_grace_period() {
        let now = Utc::now();
        let mut ws = test_workspace(SubscriptionTier::Cloud, 0.0);
        ws.subscription_status = SubscriptionStatus::Cancelled;
        ws.stripe_subscription_id = Some("sub_live_123".to_string());
        ws.subscription_period_end = Some(now + chrono::Duration::days(5));
        assert!(!billing_gate_blocks(&ws, false, now));
    }
}
