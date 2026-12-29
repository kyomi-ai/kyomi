// SPDX-License-Identifier: AGPL-3.0-or-later

//! Watch service — CRUD, scheduling, execution tracking, search, and alert lifecycle.
//!
//! Ports Python's `watch_service.py` into a shared service layer used by both
//! agent tools (Phase 9B-4) and REST endpoints (Phase 12).
//!
//! Key design decisions:
//! - Free-function pattern (`&DbPool` first arg) matching `dashboard_service.rs`
//! - 5-field cron validation with the `cron` crate (converts to 7-field internally)
//! - Rate limiting: max 5 manual runs per hour
//! - Soft-delete for alerts (deleted_at / deleted_by)

use chrono::{DateTime, LocalResult, TimeZone, Utc};
use cron::Schedule;
use kyomi_core::sql_compat;
use kyomi_core::{DbPool, Result};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

use crate::chat_service;
use crate::sync_log_service;
use kyomi_types::sync::{SyncActionType, entity_types};

// ─── Constants ────────────────────────────────────────────────────────────────

/// Maximum manual runs per hour (rate limit).
const MAX_MANUAL_RUNS_PER_HOUR: i64 = 5;

/// Human-readable descriptions for common cron patterns.
const CRON_DISPLAY: &[(&str, &str)] = &[
    ("0 * * * *", "Every hour"),
    ("0 0 * * *", "Daily at midnight UTC"),
    ("0 9 * * *", "Daily at 9:00 AM UTC"),
    ("0 9 * * 1-5", "Weekdays at 9:00 AM UTC"),
    ("0 0 * * 0", "Weekly on Sunday at midnight UTC"),
    ("0 9 * * 1", "Weekly on Monday at 9:00 AM UTC"),
    ("0 0 1 * *", "Monthly on the 1st at midnight UTC"),
    ("0 9 1 * *", "Monthly on the 1st at 9:00 AM UTC"),
    ("*/5 * * * *", "Every 5 minutes"),
    ("*/15 * * * *", "Every 15 minutes"),
    ("*/30 * * * *", "Every 30 minutes"),
    ("* * * * *", "Every minute"),
];

/// Weekday names indexed by cron day-of-week (0 = Sunday).
const WEEKDAY_NAMES: &[&str] = &["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAY_FULL_NAMES: &[&str] = &[
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

// ─── Helper row types for scalar queries ──────────────────────────────────

/// Helper for fetching a single string column.
#[derive(sqlx::FromRow)]
struct StringRow {
    value: String,
}


// ─── Update struct ──────────────────────────────────────────────────────────

/// Partial update payload for `update_watch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchUpdate {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule: Option<String>,
    /// Omission preserves the saved zone; use "UTC" to switch to UTC.
    pub timezone: Option<String>,
    pub mode: Option<String>,
    pub enabled: Option<bool>,
    pub alert_emails: Option<String>,
    pub alert_emails_enabled: Option<bool>,
    pub queries: Option<serde_json::Value>,
    pub datasource_hints: Option<serde_json::Value>,
}

/// Where a watch execution came from (KYO-1083).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionOrigin {
    pub is_scheduled: bool,
    pub is_retry: bool,
}

impl ExecutionOrigin {
    pub const MANUAL: Self = Self { is_scheduled: false, is_retry: false };

    pub const fn scheduled_retry(is_retry: bool) -> Self {
        Self { is_scheduled: true, is_retry }
    }
}

// ─── ID generation ──────────────────────────────────────────────────────────

/// Generate a watch ID in the `"watch-{uuid}"` format.
pub fn generate_watch_id() -> String {
    format!("watch-{}", uuid::Uuid::new_v4())
}

// ─── Validation helpers (pure functions, unit-testable) ─────────────────────

/// Validate watch name length (3–255 characters).
pub fn validate_watch_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.len() < 3 {
        return Err(kyomi_core::Error::BadRequest(
            "Watch name must be at least 3 characters".into(),
        ));
    }
    if trimmed.len() > 255 {
        return Err(kyomi_core::Error::BadRequest(
            "Watch name must be at most 255 characters".into(),
        ));
    }
    Ok(())
}

/// Validate watch mode is either `"alert"` or `"report"`.
pub fn validate_watch_mode(mode: &str) -> Result<()> {
    match mode {
        "alert" | "report" => Ok(()),
        _ => Err(kyomi_core::Error::BadRequest(
            "Watch mode must be 'alert' or 'report'".into(),
        )),
    }
}

/// Validate prompt has at least 10 characters.
pub fn validate_prompt_length(prompt: &str) -> Result<()> {
    if prompt.trim().len() < 10 {
        return Err(kyomi_core::Error::BadRequest(
            "Watch prompt must be at least 10 characters".into(),
        ));
    }
    Ok(())
}

// ─── Schedule parsing ───────────────────────────────────────────────────────

/// Adapt public five-field cron to cron 0.15's seven fields and Sunday=1.
/// The evaluated weekday set prevents range/step semantics from shifting.
fn library_schedule(expression: &str) -> Result<Schedule> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    let invalid = |detail: &str| {
        kyomi_core::Error::BadRequest(format!(
            "Invalid cron expression '{}': {detail}. Use standard cron format (5 fields): \
         'minute hour day-of-month month day-of-week'. Example: '0 9 * * *' (daily at 9am UTC).",
            expression.trim()
        ))
    };
    if fields.len() != 5 {
        return Err(invalid("expected 5 fields"));
    }
    if !fields.iter().all(|field| {
        field
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '*' | '-' | ',' | '/'))
    }) {
        return Err(invalid("fields must contain numeric cron syntax"));
    }
    let days = kyomi_types::cron_weekdays::evaluate_weekdays(fields[4]).map_err(invalid)?;
    let library_days = days
        .iter()
        .map(|day| (day + 1).to_string())
        .collect::<Vec<_>>()
        .join(",");
    let expanded = format!(
        "0 {} {} {} {} {} *",
        fields[0], fields[1], fields[2], fields[3], library_days
    );
    Schedule::from_str(&expanded).map_err(|_| {
        // Diagnose only public fields, never expose the internal seven-field input.
        for (index, name) in ["minute", "hour", "day-of-month", "month"]
            .iter()
            .enumerate()
        {
            let mut probe = ["0", "0", "*", "*"];
            probe[index] = fields[index];
            if Schedule::from_str(&format!(
                "0 {} {} {} {} * *",
                probe[0], probe[1], probe[2], probe[3]
            ))
            .is_err()
            {
                return invalid(&format!("invalid {name} field '{}'", fields[index]));
            }
        }
        invalid("invalid cron fields")
    })
}

/// Validate a standard numeric five-field cron expression, preserving its numbering.
pub fn parse_schedule(schedule: &str) -> Result<String> {
    library_schedule(schedule)?;
    Ok(schedule.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ─── Cron description ───────────────────────────────────────────────────────

/// Format an hour and minute into a human-readable time string.
fn format_time(hour: &str, minute: &str) -> String {
    if hour == "*" {
        if minute == "*" {
            return String::new();
        }
        if let Some(interval) = minute.strip_prefix("*/") {
            return format!("every {interval} minutes");
        }
        if minute == "0" {
            return "at the start of each hour".into();
        }
        return format!("at minute {minute}");
    }

    let hour_int: u32 = match hour.parse() {
        Ok(h) => h,
        Err(_) => return format!("at {hour}:{minute}"),
    };
    let minute_int: u32 = minute.parse().unwrap_or(0);

    let period = if hour_int < 12 { "AM" } else { "PM" };
    let display_hour = match hour_int % 12 {
        0 => 12,
        h => h,
    };

    if minute_int == 0 {
        format!("at {display_hour}:00 {period} UTC")
    } else {
        format!("at {display_hour}:{minute_int:02} {period} UTC")
    }
}

/// Format a day-of-week cron field into a human-readable string.
fn format_days_of_week(dow: &str) -> String {
    if dow == "*" {
        return String::new();
    }
    let Ok(days) = kyomi_types::cron_weekdays::evaluate_weekdays(dow) else {
        return dow.into();
    };
    if days == [1, 2, 3, 4, 5] {
        return "Weekdays".into();
    }
    if days.len() == 1 {
        return WEEKDAY_FULL_NAMES[days[0] as usize].into();
    }
    let names: Vec<&str> = days
        .iter()
        .map(|&day| WEEKDAY_NAMES[day as usize])
        .collect();
    let (init, last) = names.split_at(names.len() - 1);
    format!("{} and {}", init.join(", "), last[0])
}

/// Format a day-of-month cron field into a human-readable string.
fn format_day_of_month(dom: &str) -> String {
    if dom == "*" {
        return String::new();
    }

    if let Ok(day) = dom.parse::<u32>() {
        let suffix = ordinal_suffix(day);
        format!("on the {day}{suffix}")
    } else {
        format!("on day {dom}")
    }
}

/// Get ordinal suffix for a day number.
fn ordinal_suffix(n: u32) -> &'static str {
    if (10..=20).contains(&(n % 100)) {
        "th"
    } else {
        match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    }
}

/// Generate a human-readable description of a 5-field cron expression.
///
/// Checks a static lookup for common patterns first, then builds a dynamic
/// description from the individual fields.
pub fn describe_cron(cron_expr: &str) -> String {
    // Static lookup for common patterns
    for &(pattern, description) in CRON_DISPLAY {
        if cron_expr == pattern {
            return description.into();
        }
    }

    let parts: Vec<&str> = cron_expr.split_whitespace().collect();
    if parts.len() != 5 {
        return cron_expr.into();
    }

    let (minute, hour, day_of_month, _month, day_of_week) =
        (parts[0], parts[1], parts[2], parts[3], parts[4]);

    let time_str = format_time(hour, minute);
    let dow_str = format_days_of_week(day_of_week);
    let dom_str = format_day_of_month(day_of_month);

    // Interval pattern (every N minutes)
    if let Some(interval) = minute.strip_prefix("*/") {
        return format!("Every {interval} minutes");
    }

    // Hourly
    if hour == "*" && minute == "0" {
        if !dow_str.is_empty() {
            return format!("Every hour on {dow_str}");
        }
        return "Every hour".into();
    }

    // Weekly pattern (specific days, any date)
    if day_of_week != "*" && day_of_month == "*" {
        if !dow_str.is_empty() {
            return format!("{dow_str} {time_str}");
        }
        return format!("Weekly {time_str}");
    }

    // Monthly pattern (specific date, any day of week)
    if day_of_month != "*" && day_of_week == "*" {
        return format!("Monthly {dom_str} {time_str}");
    }

    // Daily pattern (any date, any day of week)
    if day_of_month == "*" && day_of_week == "*" {
        return format!("Daily {time_str}");
    }

    // Complex pattern — assemble what we have
    let mut desc_parts = Vec::new();
    if !dow_str.is_empty() {
        desc_parts.push(dow_str);
    }
    if !dom_str.is_empty() {
        desc_parts.push(dom_str);
    }
    if !time_str.is_empty() {
        desc_parts.push(time_str);
    }

    if desc_parts.is_empty() {
        cron_expr.into()
    } else {
        desc_parts.join(" ")
    }
}

// ─── Next-run calculation ───────────────────────────────────────────────────

/// Calculate the next fire time for a 5-field cron expression from now.
pub fn calculate_next_run(cron_expr: &str) -> Result<DateTime<Utc>> {
    calculate_next_run_after(cron_expr, Utc::now())
}

/// Calculate the first occurrence strictly after a supplied UTC instant.
/// Used by execution, deterministic previews/tests and explicit repairs.
pub fn calculate_next_run_after(cron_expr: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
    calculate_next_run_in_timezone_after(cron_expr, None, after)
}

/// Validate a named IANA zone before any schedule is persisted.
pub fn parse_timezone(timezone: Option<&str>) -> Result<chrono_tz::Tz> {
    timezone.unwrap_or("UTC").parse().map_err(|_| {
        kyomi_core::Error::BadRequest("Schedule timezone must be a valid IANA name (for example Australia/Sydney or UTC), not a numeric offset".into())
    })
}

/// One recurrence policy for creation, editing, enabling, previews and advancement.
pub fn calculate_next_run_in_timezone(cron_expr: &str, timezone: Option<&str>) -> Result<DateTime<Utc>> {
    calculate_next_run_in_timezone_after(cron_expr, timezone, Utc::now())
}

/// Enumerate wall-clock cron occurrences independently of timezone transitions.
/// Missing local times are skipped; a fold fires once at its earliest UTC instant.
/// Filtering that earliest instant also prevents a second firing after the fold's
/// first occurrence, even when the reference is in the repeated hour.
pub fn calculate_next_run_in_timezone_after(
    cron_expr: &str,
    timezone: Option<&str>,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    let zone = parse_timezone(timezone)?;
    let local_after = after.with_timezone(&zone).naive_local().and_utc();
    for wall in library_schedule(cron_expr)?.after(&local_after) {
        let candidate = match zone.from_local_datetime(&wall.naive_utc()) {
            LocalResult::None => continue,
            LocalResult::Single(time) => time.with_timezone(&Utc),
            LocalResult::Ambiguous(first, second) => first.min(second).with_timezone(&Utc),
        };
        if candidate > after {
            return Ok(candidate);
        }
    }
    Err(kyomi_core::Error::BadRequest(format!(
        "Cron expression '{cron_expr}' has no upcoming fire times"
    )))
}

/// Describe the stored wall time in its own zone, never a guessed current offset.
pub fn describe_cron_in_timezone(cron_expr: &str, timezone: Option<&str>) -> String {
    let description = describe_cron(cron_expr);
    let zone = timezone.unwrap_or("UTC");
    if description.contains("UTC") {
        description.replace("UTC", zone)
    } else {
        format!("{description} ({zone})")
    }
}

/// Dated local and UTC execution text for tools and UI previews.
pub fn describe_execution(instant: DateTime<Utc>, timezone: Option<&str>) -> Result<String> {
    let zone = parse_timezone(timezone)?;
    Ok(format!("{} {} / {} UTC", instant.with_timezone(&zone).format("%Y-%m-%d %H:%M %:z"), zone, instant.format("%Y-%m-%d %H:%M")))
}

/// A run time in the watch's own named timezone, as shown in its failure
/// email. Omitted or UTC timezones say UTC explicitly.
pub fn format_execution_time(instant: DateTime<Utc>, timezone: Option<&str>) -> String {
    match parse_timezone(timezone) {
        Ok(zone) => format!(
            "{} {}",
            instant.with_timezone(&zone).format("%Y-%m-%d %H:%M %:z"),
            timezone.unwrap_or("UTC")
        ),
        Err(_) => format!("{} UTC", instant.format("%Y-%m-%d %H:%M")),
    }
}

/// Explicit maintenance repair for persisted watch fire times. No startup hook
/// calls this. Pause all watch schedulers/writers first, then use the same fixed
/// cutoff for retries. A transaction validates enabled schedules before committing;
/// disabled watches have their fire time cleared. Stored public cron is untouched.
/// Returns the number of changed rows; a repeated repair at the same cutoff is 0.
pub async fn recalculate_watch_next_runs(db: &DbPool, cutoff: DateTime<Utc>) -> Result<u64> {
    #[derive(sqlx::FromRow)]
    struct RepairWatch {
        watch_id: String,
        schedule: String,
        timezone: Option<String>,
        enabled: bool,
        next_run_at: Option<DateTime<Utc>>,
        retry_pending: bool,
    }
    let retry_false = sql_compat::bool_false(db.is_postgres());
    let update_sql = format!(
        "UPDATE watches SET next_run_at = $1, retry_pending = {retry_false} WHERE watch_id = $2"
    );
    macro_rules! repair {
        ($pool:expr, $select:expr) => {{
            let mut tx = $pool.begin().await?;
            let watches = sqlx::query_as::<_, RepairWatch>($select)
                .fetch_all(&mut *tx)
                .await?;
            let mut changed = 0;
            for watch in watches {
                let next = if watch.enabled {
                    Some(calculate_next_run_in_timezone_after(&watch.schedule, watch.timezone.as_deref(), cutoff)?)
                } else {
                    None
                };
                if watch.next_run_at != next || watch.retry_pending {
                    changed +=
                        sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                            .bind(next)
                            .bind(&watch.watch_id)
                            .execute(&mut *tx)
                            .await?
                            .rows_affected();
                }
            }
            tx.commit().await?;
            Ok(changed)
        }};
    }
    match db {
        DbPool::Postgres(pool) => repair!(
            pool,
            "SELECT watch_id, schedule, timezone, enabled, next_run_at, retry_pending FROM watches ORDER BY watch_id FOR UPDATE"
        ),
        DbPool::Sqlite(pool) => repair!(
            pool,
            "SELECT watch_id, schedule, timezone, enabled, next_run_at, retry_pending FROM watches ORDER BY watch_id"
        ),
    }
}

// ─── Create watch ───────────────────────────────────────────────────────────

/// Create a new watch.
///
/// Validates name, prompt, mode and schedule.
/// Names may be reused; watches are identified by `watch_id`. Calculates
/// `next_run_at` from the cron schedule. INSERTs and returns the new watch.
#[allow(clippy::too_many_arguments)]
pub async fn create_watch(
    db: &DbPool,
    workspace_id: &str,
    created_by: &str,
    name: &str,
    prompt: &str,
    schedule: &str,
    timezone: Option<&str>,
    mode: &str,
    queries: Option<&serde_json::Value>,
    datasource_hints: Option<&serde_json::Value>,
    alert_emails: Option<&str>,
    alert_emails_enabled: bool,
) -> Result<kyomi_core::models::Watch> {
    // Validate inputs
    validate_watch_name(name)?;
    validate_prompt_length(prompt)?;
    validate_watch_mode(mode)?;
    let cron_schedule = parse_schedule(schedule)?;
    parse_timezone(timezone)?;

    let is_pg = db.is_postgres();

    // Calculate next run
    let next_run_at = calculate_next_run_in_timezone(&cron_schedule, timezone)?;
    let watch_id = generate_watch_id();
    let now = Utc::now();

    // Serialize JSON values for binding
    let datasource_hints_str = datasource_hints
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to serialize datasource_hints: {e}")))?;
    let queries_str = queries
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to serialize queries: {e}")))?;

    let sql = format!(
        r#"
        INSERT INTO watches (
            watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode,
            datasource_hints, queries, alert_emails,
            alert_emails_enabled, enabled, next_run_at, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $14, $7, $8::jsonb, $9::jsonb, $10, $11, {enabled}, $12, $13, $13)
        RETURNING watch_id, workspace_id, created_by, name, prompt, schedule, timezone,
                  mode, datasource_hints, queries, alert_emails,
                  alert_emails_enabled, enabled, last_run_at, last_run_status,
                  next_run_at, created_at, updated_at
        "#,
        enabled = sql_compat::bool_true(is_pg),
    );

    let watch = kyomi_core::db_fetch_one!(
        db,
        kyomi_core::models::Watch,
        sqlx::AssertSqlSafe(sql),
        &watch_id,
        workspace_id,
        created_by,
        name.trim(),
        prompt.trim(),
        &cron_schedule,
        mode,
        datasource_hints_str,
        queries_str,
        alert_emails,
        alert_emails_enabled,
        next_run_at,
        now,
        timezone
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to create watch: {e}")))?;

    tracing::info!(watch_id = %watch.watch_id, name = %watch.name, "Created watch");

    // Sync log — best-effort: log a warning and continue on failure.
    {
        let snapshot = serde_json::to_value(&watch)
            .map_err(|e| {
                tracing::error!(
                    watch_id = %watch.watch_id,
                    error = %e,
                    "failed to serialize watch for sync log entry"
                );
            })
            .ok();
        if let Err(e) = sync_log_service::write_sync_entry(
            db,
            sync_log_service::SyncEntryParams {
                entity_type: entity_types::WATCH,
                entity_id: &watch.watch_id,
                workspace_id: &watch.workspace_id,
                action: SyncActionType::Insert,
                data: snapshot,
                owner_user_id: Some(&watch.created_by),
                is_workspace_visible: false,
            },
        )
        .await
        {
            tracing::warn!(error = %e, watch_id = %watch.watch_id, "Failed to write sync log entry");
        }
    }

    Ok(watch)
}

// ─── Get watch ──────────────────────────────────────────────────────────────

/// Fetch a watch by ID, scoped to both workspace and owner.
///
/// Watches have no sharing model — they are strictly private to their
/// creator (KYO-177/KYO-179) — so this filters on `created_by` in addition
/// to `workspace_id`. A workspace member who is not the owner gets `None`,
/// identical to a watch that doesn't exist, so callers must never leak
/// existence via a different error type (see `Error::Forbidden` note on
/// callers below).
pub async fn get_watch(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
) -> Result<Option<kyomi_core::models::Watch>> {
    let sql = r#"
        SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone,
               mode, datasource_hints, queries, alert_emails,
               alert_emails_enabled, enabled, last_run_at, last_run_status,
               next_run_at, created_at, updated_at
        FROM watches
        WHERE watch_id = $1 AND workspace_id = $2 AND created_by = $3
    "#;

    let watch = kyomi_core::db_fetch_optional!(
        db,
        kyomi_core::models::Watch,
        sql,
        watch_id,
        workspace_id,
        user_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to get watch: {e}")))?;

    Ok(watch)
}

// ─── List watches ───────────────────────────────────────────────────────────

/// List a user's own watches within a workspace (newest first).
///
/// Watches are strictly private to their creator — there is no sharing
/// model. Filters to `created_by = user_id` so a caller never receives
/// another member's watches.
pub async fn list_watches(
    db: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<Vec<kyomi_core::models::Watch>> {
    let sql = r#"
        SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone,
               mode, datasource_hints, queries, alert_emails,
               alert_emails_enabled, enabled, last_run_at, last_run_status,
               next_run_at, created_at, updated_at
        FROM watches
        WHERE workspace_id = $1 AND created_by = $2
        ORDER BY created_at DESC
    "#;

    let watches =
        kyomi_core::db_fetch_all!(db, kyomi_core::models::Watch, sql, workspace_id, user_id)
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to list watches: {e}")))?;

    Ok(watches)
}

// ─── Sync helpers ─────────────────────────────────────────────────────────────

/// List a user's own watches within a workspace, returning the full Watch
/// records as JSON values for the sync bootstrap protocol.
///
/// Watches and their alert history are strictly private to their creator —
/// there is no sharing model. Filters to `created_by = user_id` so a
/// bootstrapping client never receives another member's watches.
pub async fn list_watches_for_sync(
    db: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<Vec<serde_json::Value>> {
    let sql = r#"
        SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone,
               mode, datasource_hints, queries, alert_emails,
               alert_emails_enabled, enabled, last_run_at, last_run_status,
               next_run_at, created_at, updated_at
        FROM watches
        WHERE workspace_id = $1 AND created_by = $2
        ORDER BY created_at DESC
    "#;

    let watches =
        kyomi_core::db_fetch_all!(db, kyomi_core::models::Watch, sql, workspace_id, user_id)
            .map_err(|e| {
                kyomi_core::Error::Internal(format!("failed to list watches for sync: {e}"))
            })?;

    let values = watches
        .into_iter()
        .map(|w| serde_json::to_value(&w).unwrap_or_default())
        .collect();

    Ok(values)
}

/// Count a user's own watches within a workspace — the same scope as
/// [`list_watches_for_sync`], just `COUNT(*)` instead of the full rows.
///
/// Used by the sync protocol's per-entity-type count reconciliation
/// (KYO-480) so a client can detect a diverged local cache without a full
/// re-bootstrap. Indexed via `idx_watches_workspace` and `idx_watches_creator`
/// (bitmap AND on Postgres); there is no single composite `(workspace_id,
/// created_by)` index, but per-workspace watch volumes are small enough that
/// this has not been worth adding.
pub async fn count_watches_for_sync(
    db: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<i64> {
    let sql = "SELECT COUNT(*) FROM watches WHERE workspace_id = $1 AND created_by = $2";
    kyomi_core::db_fetch_scalar!(db, i64, sql, workspace_id, user_id).map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to count watches for sync: {e}"))
    })
}

// ─── List enabled watches ───────────────────────────────────────────────────

/// List all enabled watches across all workspaces (for the scheduler).
pub async fn list_enabled_watches(db: &DbPool) -> Result<Vec<kyomi_core::models::Watch>> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone,
               mode, datasource_hints, queries, alert_emails,
               alert_emails_enabled, enabled, last_run_at, last_run_status,
               next_run_at, created_at, updated_at
        FROM watches
        WHERE enabled = {enabled}
        "#,
        enabled = sql_compat::bool_true(is_pg),
    );

    let watches = kyomi_core::db_fetch_all!(db, kyomi_core::models::Watch, sqlx::AssertSqlSafe(sql))
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to list enabled watches: {e}")))?;

    Ok(watches)
}

// ─── Update watch ───────────────────────────────────────────────────────────

/// Update a watch with partial fields.
///
/// Uses dynamic UPDATE with `param_idx` tracking (same pattern as
/// `chat_service.rs:670–716`). Recalculates `next_run_at` when the
/// schedule changes, and sets/clears it on enable/disable.
///
/// Owner-scoped: the initial fetch and the `UPDATE` itself both filter on
/// `created_by = user_id`. The `UPDATE`-level guard is defence-in-depth —
/// it closes the TOCTOU window between the fetch and the write, so even a
/// racing ownership change (or a bug in the fetch gate) can't let a
/// non-owner's write land.
pub async fn update_watch(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
    updates: &WatchUpdate,
) -> Result<kyomi_core::models::Watch> {
    // Fetch current watch for schedule-dependent logic
    let current = get_watch(db, watch_id, workspace_id, user_id).await?;
    let current = current.ok_or_else(|| {
        kyomi_core::Error::NotFound(format!("Watch {watch_id} not found"))
    })?;

    // Validate any provided fields
    if let Some(ref name) = updates.name {
        validate_watch_name(name)?;
    }
    if let Some(ref prompt) = updates.prompt {
        validate_prompt_length(prompt)?;
    }
    if let Some(ref mode) = updates.mode {
        validate_watch_mode(mode)?;
    }

    // Validate and parse schedule if changed
    let parsed_schedule = updates
        .schedule
        .as_deref()
        .map(parse_schedule)
        .transpose()?;

    let timezone = updates.timezone.as_deref().or(current.timezone.as_deref());
    parse_timezone(timezone)?;
    // Only an actual schedule/timezone/enabled change rewrites the schedule
    // time and clears a pending second try; clients may resend unchanged
    // fields (for example the whole watch form) while editing the name.
    let schedule_changed = parsed_schedule
        .as_deref()
        .is_some_and(|schedule| schedule != current.schedule.as_str());
    let current_timezone = current.timezone.as_deref().unwrap_or("UTC");
    let timezone_changed = updates
        .timezone
        .as_deref()
        .is_some_and(|zone| zone != current_timezone);
    let enabled_changed = updates
        .enabled
        .is_some_and(|enabled| enabled != current.enabled);
    let next_run_at = if schedule_changed || timezone_changed || enabled_changed {
        Some(if updates.enabled.unwrap_or(current.enabled) {
            Some(calculate_next_run_in_timezone(parsed_schedule.as_deref().unwrap_or(&current.schedule), timezone)?)
        } else {
            None
        })
    } else {
        None
    };

    // Build dynamic UPDATE
    let mut set_parts: Vec<String> = Vec::new();
    let mut param_idx = 4u32; // $1 = watch_id, $2 = workspace_id, $3 = user_id (created_by)

    if updates.name.is_some() {
        set_parts.push(format!("name = ${param_idx}"));
        param_idx += 1;
    }
    if updates.prompt.is_some() {
        set_parts.push(format!("prompt = ${param_idx}"));
        param_idx += 1;
    }
    if parsed_schedule.is_some() {
        set_parts.push(format!("schedule = ${param_idx}"));
        param_idx += 1;
    }
    if updates.timezone.is_some() {
        set_parts.push(format!("timezone = ${param_idx}"));
        param_idx += 1;
    }
    if updates.mode.is_some() {
        set_parts.push(format!("mode = ${param_idx}"));
        param_idx += 1;
    }
    if updates.enabled.is_some() {
        set_parts.push(format!("enabled = ${param_idx}"));
        param_idx += 1;
    }
    if updates.alert_emails.is_some() {
        set_parts.push(format!("alert_emails = ${param_idx}"));
        param_idx += 1;
    }
    if updates.alert_emails_enabled.is_some() {
        set_parts.push(format!("alert_emails_enabled = ${param_idx}"));
        param_idx += 1;
    }
    if updates.queries.is_some() {
        set_parts.push(format!("queries = ${param_idx}::jsonb"));
        param_idx += 1;
    }
    if updates.datasource_hints.is_some() {
        set_parts.push(format!("datasource_hints = ${param_idx}::jsonb"));
        param_idx += 1;
    }
    if next_run_at.is_some() {
        set_parts.push(format!("next_run_at = ${param_idx}"));
        param_idx += 1;
        // A schedule, timezone or enabled change makes the next run a normal
        // scheduled occurrence, never a second try carried over from before.
        set_parts.push(format!(
            "retry_pending = {}",
            sql_compat::bool_false(db.is_postgres())
        ));
    }

    // Always update updated_at
    set_parts.push(format!("updated_at = ${param_idx}"));

    if set_parts.len() == 1 {
        // Only updated_at — no real changes, just return current
        return Ok(current);
    }

    let sql = format!(
        r#"UPDATE watches SET {} WHERE watch_id = $1 AND workspace_id = $2 AND created_by = $3
           RETURNING watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode,
                     datasource_hints, queries, alert_emails,
                     alert_emails_enabled, enabled, last_run_at, last_run_status,
                     next_run_at, created_at, updated_at"#,
        set_parts.join(", ")
    );

    let now = Utc::now();

    // Dynamic SQL with variable bind chain — need manual match dispatch
    macro_rules! bind_update_params {
        ($query:expr) => {{
            let mut q = $query;
            if let Some(ref name) = updates.name {
                q = q.bind(name.trim());
            }
            if let Some(ref prompt) = updates.prompt {
                q = q.bind(prompt.trim());
            }
            if let Some(ref sched) = parsed_schedule {
                q = q.bind(sched.as_str());
            }
            if let Some(ref timezone) = updates.timezone {
                q = q.bind(timezone.as_str());
            }
            if let Some(ref mode) = updates.mode {
                q = q.bind(mode.as_str());
            }
            if let Some(enabled) = updates.enabled {
                q = q.bind(enabled);
            }
            if let Some(ref emails) = updates.alert_emails {
                let value: Option<&str> = if emails.is_empty() { None } else { Some(emails.as_str()) };
                q = q.bind(value);
            }
            if let Some(emails_enabled) = updates.alert_emails_enabled {
                q = q.bind(emails_enabled);
            }
            if let Some(ref queries_val) = updates.queries {
                let s = serde_json::to_string(queries_val).unwrap_or_default();
                q = q.bind(s);
            }
            if let Some(ref hints) = updates.datasource_hints {
                let s = serde_json::to_string(hints).unwrap_or_default();
                q = q.bind(s);
            }
            if let Some(ref nra) = next_run_at {
                q = q.bind(*nra);
            }
            q = q.bind(now);
            q
        }};
    }

    let watch = kyomi_core::db_with_pool!(db, |p| {
        let q = sqlx::query_as::<_, kyomi_core::models::Watch>(sqlx::AssertSqlSafe(sql))
            .bind(watch_id)
            .bind(workspace_id)
            .bind(user_id);
        bind_update_params!(q).fetch_one(p).await
    })
    .map_err(|e| match e {
        // fetch_one on a zero-row result means the created_by guard hit —
        // i.e. the caller isn't the owner. The earlier get_watch() call
        // already returned NotFound for a non-owner in the common case;
        // this only fires if ownership changed between the fetch and the
        // write (the TOCTOU window this guard exists to close).
        sqlx::Error::RowNotFound => {
            kyomi_core::Error::NotFound(format!("Watch {watch_id} not found"))
        }
        e => kyomi_core::Error::Internal(format!("failed to update watch: {e}")),
    })?;

    tracing::info!(watch_id = %watch_id, "Updated watch");

    // Sync log — best-effort: log a warning and continue on failure.
    {
        let snapshot = serde_json::to_value(&watch)
            .map_err(|e| {
                tracing::error!(
                    watch_id = %watch_id,
                    error = %e,
                    "failed to serialize watch for sync log entry"
                );
            })
            .ok();
        if let Err(e) = sync_log_service::write_sync_entry(
            db,
            sync_log_service::SyncEntryParams {
                entity_type: entity_types::WATCH,
                entity_id: &watch.watch_id,
                workspace_id: &watch.workspace_id,
                action: SyncActionType::Update,
                data: snapshot,
                owner_user_id: Some(&watch.created_by),
                is_workspace_visible: false,
            },
        )
        .await
        {
            tracing::warn!(error = %e, watch_id = %watch_id, "Failed to write sync log entry");
        }
    }

    Ok(watch)
}

// ─── Delete watch ───────────────────────────────────────────────────────────

/// Delete a watch by ID, scoped to both workspace and owner.
///
/// Returns the deleted watch's `created_by` (the owner) so callers can route
/// the private live-sync broadcast correctly. Watches have no sharing model —
/// only the creator may ever delete them — so the `DELETE` filters on
/// `created_by = user_id` directly (no separate ownership check needed: a
/// non-owner's delete simply matches zero rows and falls through to the
/// same `NotFound` a nonexistent watch_id would produce), and no separate
/// SELECT is needed to recover the owner: `RETURNING created_by` gets it
/// from the same statement.
pub async fn delete_watch(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
) -> Result<String> {
    let sql = r#"
        DELETE FROM watches WHERE watch_id = $1 AND workspace_id = $2 AND created_by = $3
        RETURNING created_by AS value
    "#;

    let deleted: Option<StringRow> =
        kyomi_core::db_fetch_optional!(db, StringRow, sql, watch_id, workspace_id, user_id)
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to delete watch: {e}")))?;

    let created_by = deleted
        .ok_or_else(|| kyomi_core::Error::NotFound(format!("Watch {watch_id} not found")))?
        .value;

    tracing::info!(watch_id = %watch_id, "Deleted watch");

    // Sync log — best-effort: log a warning and continue on failure.
    if let Err(e) = sync_log_service::write_sync_entry(
        db,
        sync_log_service::SyncEntryParams {
            entity_type: entity_types::WATCH,
            entity_id: watch_id,
            workspace_id,
            action: SyncActionType::Delete,
            data: None,
            owner_user_id: Some(&created_by),
            is_workspace_visible: false,
        },
    )
    .await
    {
        tracing::warn!(error = %e, watch_id = %watch_id, "Failed to write sync log entry");
    }

    Ok(created_by)
}

// ─── Toggle watch ───────────────────────────────────────────────────────────

/// Enable or disable a watch.
pub async fn toggle_watch(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
    enabled: bool,
) -> Result<kyomi_core::models::Watch> {
    update_watch(
        db,
        watch_id,
        workspace_id,
        user_id,
        &WatchUpdate {
            enabled: Some(enabled),
            ..Default::default()
        },
    )
    .await
}

// ─── Executions ─────────────────────────────────────────────────────────────

/// Get execution history for a watch (newest first, limited).
pub async fn get_executions(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
    limit: u32,
) -> Result<Vec<kyomi_core::models::WatchExecution>> {
    // Verify watch belongs to workspace AND is owned by the caller — this
    // is the sole authorization gate for the unscoped `watch_id`-only query
    // below (see the comment on that query for why it doesn't need its own
    // `created_by` filter).
    let watch = get_watch(db, watch_id, workspace_id, user_id).await?;
    if watch.is_none() {
        return Ok(Vec::new());
    }

    let limit_i64 = limit as i64;
    // Deliberately keyed on `watch_id` alone (no `workspace_id`/`created_by`
    // filter here): the `get_watch` call above has already established that
    // `watch_id` belongs to `workspace_id` AND is owned by `user_id`. This
    // guard must not be removed — without it, this query would return
    // execution history for any watch_id regardless of caller.
    let sql = r#"
        SELECT id, watch_id, watch_name, mode, workspace_id, session_id,
               started_at, completed_at, status, agent_response, error_message,
               input_tokens, output_tokens, cost_estimate, execution_trace,
               alert_triggered, notification_id, read_at, deleted_at, deleted_by, created_by,
               llm_provider, llm_model, llm_mode, batch_ids, batch_fallback_reason
        FROM watch_executions
        WHERE watch_id = $1
        ORDER BY started_at DESC
        LIMIT $2
    "#;

    let executions = kyomi_core::db_fetch_all!(
        db,
        kyomi_core::models::WatchExecution,
        sql,
        watch_id,
        limit_i64
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to get executions: {e}")))?;

    Ok(executions)
}

/// Get a specific execution by ID with watch verification.
pub async fn get_execution_by_id(
    db: &DbPool,
    watch_id: &str,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<Option<kyomi_core::models::WatchExecution>> {
    // Verify watch belongs to workspace AND is owned by the caller — this
    // is the sole authorization gate for the unscoped `watch_id`-only query
    // below (see the comment on that query for why it doesn't need its own
    // `created_by` filter).
    let watch = get_watch(db, watch_id, workspace_id, user_id).await?;
    if watch.is_none() {
        return Ok(None);
    }

    // Deliberately keyed on `id`/`watch_id` alone (no `workspace_id`/
    // `created_by` filter here): the `get_watch` call above has already
    // established that `watch_id` belongs to `workspace_id` AND is owned by
    // `user_id`. This guard must not be removed — without it, this query
    // would return an execution for any watch_id regardless of caller.
    let sql = r#"
        SELECT id, watch_id, watch_name, mode, workspace_id, session_id,
               started_at, completed_at, status, agent_response, error_message,
               input_tokens, output_tokens, cost_estimate, execution_trace,
               alert_triggered, notification_id, read_at, deleted_at, deleted_by, created_by,
               llm_provider, llm_model, llm_mode, batch_ids, batch_fallback_reason
        FROM watch_executions
        WHERE id = $1 AND watch_id = $2
    "#;

    let execution = kyomi_core::db_fetch_optional!(
        db,
        kyomi_core::models::WatchExecution,
        sql,
        execution_id,
        watch_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to get execution: {e}")))?;

    Ok(execution)
}

/// Get a specific execution by ID only (works even if watch is deleted).
///
/// Owner-scoped directly on `watch_executions.created_by` (KYO-179 review
/// gap). This function exists specifically so callers can look up an
/// execution/alert *without* going through `get_watch` first — its whole
/// purpose is to work after the parent watch has been deleted, which is
/// exactly why `watch_executions.created_by` was denormalized onto this
/// table in `20260725000000_add_created_by_to_watch_executions.sql`: once
/// `watch_id` goes `NULL` (`ON DELETE SET NULL`), there is no `watches` row
/// left to join back to for an ownership check. `created_by` is populated
/// for every execution at creation time from the owning watch
/// (`execute_watch` passes `watch.created_by` into `create_execution`), and
/// is backfilled for pre-existing rows by that same migration, so filtering
/// on it directly is both correct and matches the pattern already used by
/// `list_alerts` (`we.workspace_id = $1 AND we.created_by = $2`) and by
/// `get_execution_by_id` (which gates via `get_watch`, itself filtered on
/// `created_by`). `execution_id` is a sequential integer and therefore
/// trivially enumerable — a non-owner must get `None`, never a `Forbidden`
/// that would confirm the ID exists.
pub async fn get_execution_by_id_only(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<Option<kyomi_core::models::WatchExecution>> {
    let sql = r#"
        SELECT id, watch_id, watch_name, mode, workspace_id, session_id,
               started_at, completed_at, status, agent_response, error_message,
               input_tokens, output_tokens, cost_estimate, execution_trace,
               alert_triggered, notification_id, read_at, deleted_at, deleted_by, created_by,
               llm_provider, llm_model, llm_mode, batch_ids, batch_fallback_reason
        FROM watch_executions
        WHERE id = $1 AND workspace_id = $2 AND created_by = $3
    "#;

    let execution = kyomi_core::db_fetch_optional!(
        db,
        kyomi_core::models::WatchExecution,
        sql,
        execution_id,
        workspace_id,
        user_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to get execution: {e}")))?;

    Ok(execution)
}

/// Create a new execution record (called when a watch starts running).
pub async fn create_execution(
    db: &DbPool,
    watch_id: &str,
    watch_name: &str,
    workspace_id: &str,
    mode: kyomi_core::WatchMode,
    created_by: &str,
    origin: ExecutionOrigin,
) -> Result<kyomi_core::models::WatchExecution> {
    let is_pg = db.is_postgres();
    let mode_str = mode.as_ref();

    let sql = format!(
        r#"
        INSERT INTO watch_executions (
            watch_id, watch_name, mode, workspace_id, status,
            started_at, alert_triggered, created_by, is_scheduled, is_retry
        )
        VALUES ($1, $2, $3, $4, 'running', {now}, {false_val}, $5, $6, $7)
        RETURNING id, watch_id, watch_name, mode, workspace_id, session_id,
                  started_at, completed_at, status, agent_response, error_message,
                  input_tokens, output_tokens, cost_estimate, execution_trace,
                  alert_triggered, notification_id, read_at, deleted_at, deleted_by, created_by,
               llm_provider, llm_model, llm_mode, batch_ids, batch_fallback_reason
        "#,
        now = sql_compat::now(is_pg),
        false_val = sql_compat::bool_false(is_pg),
    );

    let execution = kyomi_core::db_fetch_one!(
        db,
        kyomi_core::models::WatchExecution,
        sqlx::AssertSqlSafe(sql),
        watch_id,
        watch_name,
        mode_str,
        workspace_id,
        created_by,
        origin.is_scheduled,
        origin.is_retry
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to create execution: {e}")))?;

    tracing::info!(
        execution_id = execution.id,
        watch_id = %watch_id,
        "Created watch execution"
    );
    Ok(execution)
}

/// A due watch whose occurrence was claimed in the same transaction that
/// created its execution record.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct ClaimedRun {
    pub execution_id: i32,
}

/// Claim a due watch occurrence and create its execution record atomically.
///
/// The compare-and-swap consumes the pending retry flag only in the same
/// transaction that leaves a durable running execution row, so a crash or
/// error right after the claim is recoverable by orphan recovery instead of
/// losing the occurrence.
pub async fn claim_due_watch_run(
    db: &DbPool,
    watch_id: &str,
    old_next_run_at: DateTime<Utc>,
    old_retry_pending: bool,
    new_next_run_at: DateTime<Utc>,
    is_retry: bool,
) -> Result<Option<ClaimedRun>> {
    let is_pg = db.is_postgres();
    let bool_true = sql_compat::bool_true(is_pg);
    let bool_false = sql_compat::bool_false(is_pg);
    let now_fn = sql_compat::now(is_pg);
    let update_sql = format!(
        "UPDATE watches \
         SET next_run_at = $1, retry_pending = $2 \
         WHERE watch_id = $3 AND next_run_at = $4 AND retry_pending = $5 \
           AND enabled = {bool_true}"
    );
    let insert_sql = format!(
        "INSERT INTO watch_executions \
            (watch_id, watch_name, mode, workspace_id, status, started_at, alert_triggered, \
             created_by, is_scheduled, is_retry) \
         SELECT watch_id, name, mode, workspace_id, 'running', {now_fn}, {bool_false}, \
                created_by, {bool_true}, $1 \
         FROM watches WHERE watch_id = $2 \
         RETURNING id AS execution_id"
    );
    macro_rules! claim {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let updated = sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                .bind(new_next_run_at)
                .bind(false)
                .bind(watch_id)
                .bind(old_next_run_at)
                .bind(old_retry_pending)
                .execute(&mut *tx)
                .await?;
            if updated.rows_affected() != 1 {
                tx.commit().await?;
                return Ok(None);
            }
            let row = sqlx::query_as::<_, ClaimedRun>(sqlx::AssertSqlSafe(insert_sql.as_str()))
                .bind(is_retry)
                .bind(watch_id)
                .fetch_optional(&mut *tx)
                .await?;
            if row.is_none() {
                tx.rollback().await?;
                return Ok(None);
            }
            tx.commit().await?;
            Ok(row)
        }};
    }
    match db {
        DbPool::Postgres(pool) => claim!(pool),
        DbPool::Sqlite(pool) => claim!(pool),
    }
}

/// When an existing execution started, for a scheduler-claimed run.
pub async fn execution_started_at(db: &DbPool, execution_id: i32) -> Result<Option<DateTime<Utc>>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        started_at: DateTime<Utc>,
    }
    let row = kyomi_core::db_fetch_optional!(
        db,
        Row,
        "SELECT started_at FROM watch_executions WHERE id = $1",
        execution_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to load execution start: {e}")))?;
    Ok(row.map(|r| r.started_at))
}

/// Complete an execution record with results.
#[allow(clippy::too_many_arguments)]
pub async fn complete_execution(
    db: &DbPool,
    execution_id: i32,
    status: kyomi_core::WatchExecutionStatus,
    agent_response: Option<&str>,
    error_message: Option<&str>,
    input_tokens: i32,
    output_tokens: i32,
    cost_estimate: Option<f64>,
    alert_triggered: bool,
    notification_id: Option<&str>,
    execution_trace: Option<&serde_json::Value>,
) -> Result<kyomi_core::models::WatchExecution> {
    let is_pg = db.is_postgres();
    let status_str = status.as_ref();

    let trace_str = execution_trace
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to serialize execution_trace: {e}")))?;

    // Postgres needs explicit TEXT→JSONB cast; SQLite stores JSON as TEXT natively
    let trace_cast = if is_pg { "::jsonb" } else { "" };
    let sql = format!(
        r#"
        UPDATE watch_executions
        SET completed_at = {now},
            status = $2,
            agent_response = $3,
            error_message = $4,
            input_tokens = $5,
            output_tokens = $6,
            cost_estimate = $7,
            alert_triggered = $8,
            notification_id = $9,
            execution_trace = $10{trace_cast}
        WHERE id = $1
        RETURNING id, watch_id, watch_name, mode, workspace_id, session_id,
                  started_at, completed_at, status, agent_response, error_message,
                  input_tokens, output_tokens, cost_estimate, execution_trace,
                  alert_triggered, notification_id, read_at, deleted_at, deleted_by, created_by,
               llm_provider, llm_model, llm_mode, batch_ids, batch_fallback_reason
        "#,
        now = sql_compat::now(is_pg),
    );

    let execution = kyomi_core::db_fetch_one!(
        db,
        kyomi_core::models::WatchExecution,
        sqlx::AssertSqlSafe(sql),
        execution_id,
        status_str,
        agent_response,
        error_message,
        input_tokens,
        output_tokens,
        cost_estimate,
        alert_triggered,
        notification_id,
        trace_str
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to complete execution: {e}"))
    })?;

    tracing::info!(
        execution_id = execution_id,
        status = %status,
        "Completed watch execution"
    );
    Ok(execution)
}

/// The reason stored when a watch run is skipped because no LLM is configured.
/// Such a run records `no_alert` but is not a successful check.
pub const LLM_NOT_CONFIGURED_SKIP_REASON: &str =
    "LLM not configured. Add ANTHROPIC_API_KEY or LLM_API_KEY to enable watch AI analysis.";

// ─── Failure retry state (KYO-1083) ─────────────────────────────────────────

/// Mark the next scheduled run as the second try of a failed scheduled run.
///
/// Leaves `next_run_at` alone when the watch's own next scheduled run is no
/// later than `retry_at` (that run is the second try); otherwise brings
/// `next_run_at` forward to `retry_at`. Returns whether this call set it.
pub async fn schedule_watch_retry(
    db: &DbPool,
    watch_id: &str,
    retry_at: DateTime<Utc>,
) -> Result<bool> {
    let is_pg = db.is_postgres();
    let bool_true = sql_compat::bool_true(is_pg);
    let bool_false = sql_compat::bool_false(is_pg);
    let sql = format!(
        "UPDATE watches \
         SET next_run_at = CASE \
                 WHEN next_run_at IS NOT NULL AND next_run_at <= $1 THEN next_run_at \
                 ELSE $1 \
             END, \
             retry_pending = {bool_true} \
         WHERE watch_id = $2 AND enabled = {bool_true} AND retry_pending = {bool_false}"
    );
    let res = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), retry_at, watch_id)
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to schedule watch retry: {e}")))?;
    Ok(res.rows_affected() == 1)
}

/// Claim the one failure email for the current failing streak. False when an
/// email was already sent for this streak or the watch is gone/disabled.
pub async fn claim_failure_notification(db: &DbPool, watch_id: &str) -> Result<bool> {
    let is_pg = db.is_postgres();
    let bool_true = sql_compat::bool_true(is_pg);
    let bool_false = sql_compat::bool_false(is_pg);
    let sql = format!(
        "UPDATE watches SET failure_notified = {bool_true} \
         WHERE watch_id = $1 AND enabled = {bool_true} AND failure_notified = {bool_false}"
    );
    let res = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), watch_id)
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to claim failure email: {e}")))?;
    Ok(res.rows_affected() == 1)
}

/// Clear the failure-email latch: after a successful run, or after a claimed
/// email could not be sent so a later second-try failure may try again.
pub async fn clear_failure_notification(db: &DbPool, watch_id: &str) -> Result<()> {
    let bool_true = sql_compat::bool_true(db.is_postgres());
    let bool_false = sql_compat::bool_false(db.is_postgres());
    let sql = format!(
        "UPDATE watches SET failure_notified = {bool_false} \
         WHERE watch_id = $1 AND failure_notified = {bool_true}"
    );
    kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), watch_id)
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to clear failure email: {e}")))?;
    Ok(())
}

/// Record that a watch run succeeded: end the failing streak and cancel any
/// pending second try (recomputing the watch's normal next scheduled run when
/// a pending retry had pulled `next_run_at` forward).
pub async fn record_successful_run(db: &DbPool, watch_id: &str) -> Result<()> {
    #[derive(sqlx::FromRow)]
    struct State {
        schedule: String,
        timezone: Option<String>,
        retry_pending: bool,
    }
    let state = kyomi_core::db_fetch_optional!(
        db,
        State,
        "SELECT schedule, timezone, retry_pending FROM watches WHERE watch_id = $1",
        watch_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to load watch after success: {e}")))?;
    if let Some(state) = state
        && state.retry_pending
    {
        let next = calculate_next_run_in_timezone(&state.schedule, state.timezone.as_deref())?;
        let bool_true = sql_compat::bool_true(db.is_postgres());
        let bool_false = sql_compat::bool_false(db.is_postgres());
        let sql = format!(
            "UPDATE watches SET next_run_at = $1, retry_pending = {bool_false} \
             WHERE watch_id = $2 AND retry_pending = {bool_true}"
        );
        kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), next, watch_id).map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to clear pending retry on success: {e}"))
        })?;
    }
    clear_failure_notification(db, watch_id).await
}

/// Minimal fallback to mark an execution as failed when `complete_execution` itself errors.
///
/// Only touches `status`, `error_message`, and `completed_at` — avoids columns with
/// potential type mismatches (e.g. `execution_trace` jsonb) so this always succeeds.
pub async fn fail_execution_minimal(
    db: &DbPool,
    execution_id: i32,
    error_message: &str,
) -> Result<()> {
    let is_pg = db.is_postgres();
    let now_fn = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE watch_executions \
         SET status = 'error', \
             error_message = $2, \
             completed_at = {now_fn} \
         WHERE id = $1"
    );
    kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), execution_id, error_message)
        .map_err(|e| kyomi_core::Error::Internal(format!("minimal execution update failed: {e}")))?;
    Ok(())
}

// ─── Rate limiting ──────────────────────────────────────────────────────────

/// Check if a watch can be manually executed now.
///
/// Returns `(can_run, reason)`. If `can_run` is false, `reason` explains why.
///
/// `get_watch` is now owner-scoped (KYO-179), so this doubles as the
/// authorization gate for manual runs — a non-owner gets "Watch not found",
/// same as a nonexistent watch_id.
pub async fn can_run_watch_now(
    db: &DbPool,
    watch_id: &str,
    workspace_id: &str,
    user_id: &str,
) -> Result<(bool, String)> {
    let is_pg = db.is_postgres();

    // Verify watch exists and is owned by the caller
    let watch = get_watch(db, watch_id, workspace_id, user_id).await?;
    if watch.is_none() {
        return Ok((false, "Watch not found".into()));
    }

    // Check for running executions. If any have been running longer than
    // 5 minutes, mark them as failed (they likely crashed or timed out)
    // so the watch isn't permanently stuck.
    let stale_cutoff = Utc::now() - chrono::Duration::minutes(5);
    let stale_count: i64 = kyomi_core::db_fetch_scalar!(
        db,
        i64,
        sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM watch_executions WHERE watch_id = $1 AND status = 'running' \
               AND {} AND started_at < $2",
            crate::watch_batch_service::NOT_A_BATCH_RUN
        )),
        watch_id,
        stale_cutoff
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to check stale executions: {e}"))
    })?;

    if stale_count > 0 {
        let expire_sql = format!(
            r#"UPDATE watch_executions
               SET status = 'error', completed_at = {now},
                   error_message = 'Execution timed out after 5 minutes'
               WHERE watch_id = $1 AND status = 'running'
                 AND {not_batch} AND started_at < $2"#,
            now = sql_compat::now(is_pg),
            not_batch = crate::watch_batch_service::NOT_A_BATCH_RUN,
        );

        kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(expire_sql), watch_id, stale_cutoff)
            .map_err(|e| {
                kyomi_core::Error::Internal(format!("failed to expire stale executions: {e}"))
            })?;

        tracing::warn!(
            watch_id = %watch_id,
            stale_count = stale_count,
            "Expired stale watch executions stuck in 'running' state"
        );
    }

    // After expiring stale ones, check if any are genuinely still running.
    // A batch-mode run (KYO-973) is exempt from the 5-minute expiry above (it
    // legitimately waits for hours, governed by its lease and deadline) and
    // counts as running while it waits on a batch.
    let running_count: i64 = kyomi_core::db_fetch_scalar!(
        db,
        i64,
        "SELECT COUNT(*) FROM watch_executions WHERE watch_id = $1 \
           AND status IN ('running', 'waiting_batch') LIMIT 1",
        watch_id
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to check running executions: {e}"))
    })?;

    if running_count > 0 {
        return Ok((false, "Watch is already running".into()));
    }

    // Rate limit: max 5 manual runs per hour (skip in dev mode)
    let is_dev = kyomi_core::env_vars::var(kyomi_core::env_name!("FRONTEND_URL"))
        .unwrap_or_default()
        .contains("localhost");

    if !is_dev {
        let one_hour_ago = Utc::now() - chrono::Duration::hours(1);
        let recent_runs: i64 = kyomi_core::db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM watch_executions WHERE watch_id = $1 AND started_at >= $2",
            watch_id,
            one_hour_ago
        )
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to count recent runs: {e}"))
        })?;

        if recent_runs >= MAX_MANUAL_RUNS_PER_HOUR {
            return Ok((
                false,
                "Rate limit exceeded. Maximum 5 runs per hour.".into(),
            ));
        }
    }

    Ok((true, "OK".into()))
}

// ─── Run status update ──────────────────────────────────────────────────────

/// Update watch after an execution (called by the scheduler).
///
/// When `next_run_at` is `None`, the existing `next_run_at` value is
/// preserved (the scheduler's CAS update already set the correct next
/// run time before spawning the execution).
pub async fn update_watch_run_status(
    db: &DbPool,
    watch_id: &str,
    status: &str,
    next_run_at: Option<DateTime<Utc>>,
) -> Result<()> {
    let is_pg = db.is_postgres();

    match next_run_at {
        Some(nra) => {
            let sql = format!(
                r#"
                UPDATE watches
                SET last_run_at = {now},
                    last_run_status = $2,
                    next_run_at = $3
                WHERE watch_id = $1
                "#,
                now = sql_compat::now(is_pg),
            );
            kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), watch_id, status, nra)
        }
        None => {
            // Don't touch next_run_at — scheduler's CAS already set it
            let sql = format!(
                r#"
                UPDATE watches
                SET last_run_at = {now},
                    last_run_status = $2
                WHERE watch_id = $1
                "#,
                now = sql_compat::now(is_pg),
            );
            kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), watch_id, status)
        }
    }
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to update watch run status: {e}"))
    })?;

    Ok(())
}

/// Whether the watch's latest `no_alert` execution is a real alert run whose
/// LLM executed and found nothing to report. An LLM-not-configured skip also
/// stores `no_alert` (even when a resumed batch row still has `llm_mode` set),
/// but stores the skip reason as its response, so it is not a success.
pub async fn latest_run_is_llm_no_alert(db: &DbPool, watch_id: &str) -> Result<bool> {
    #[derive(sqlx::FromRow)]
    struct Latest {
        llm_mode: Option<String>,
        agent_response: Option<String>,
    }
    let row = kyomi_core::db_fetch_optional!(
        db,
        Latest,
        "SELECT llm_mode, agent_response FROM watch_executions \
         WHERE watch_id = $1 AND status = 'no_alert' AND completed_at IS NOT NULL \
         ORDER BY completed_at DESC, id DESC LIMIT 1",
        watch_id
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!(
            "failed to check whether the latest watch run was a real no-alert success: {e}"
        ))
    })?;
    Ok(row.is_some_and(|row| {
        row.llm_mode.is_some()
            && row.agent_response.as_deref() != Some(LLM_NOT_CONFIGURED_SKIP_REASON)
    }))
}

/// Whether the watch has a successful run that completed at or after
/// `failed_run_started_at`, excluding the failed execution itself.
///
/// Used when recovering an orphaned, reaped or shutdown-interrupted failure:
/// an older failure must not overwrite a later success or schedule a retry
/// after the watch already checked successfully. A successful `success` run
/// always counts; `no_alert` counts only when the LLM ran (`llm_mode` set),
/// because an LLM-not-configured skip also records `no_alert`.
pub async fn has_successful_run_after(
    db: &DbPool,
    watch_id: &str,
    failed_execution_id: i32,
    failed_run_started_at: DateTime<Utc>,
) -> Result<bool> {
    #[derive(sqlx::FromRow)]
    struct FinishedRun {
        status: String,
        completed_at: DateTime<Utc>,
        agent_response: Option<String>,
        llm_mode: Option<String>,
    }
    // Compare timestamps in Rust: SQLite stores production rows as
    // `datetime('now')` text while bound DateTimes encode with `T`/offset, so
    // SQL text comparison misorders same-day values.
    let rows = kyomi_core::db_fetch_all!(
        db,
        FinishedRun,
        "SELECT status, completed_at, agent_response, llm_mode FROM watch_executions \
         WHERE watch_id = $1 \
           AND id <> $2 \
           AND completed_at IS NOT NULL \
           AND status IN ('success', 'no_alert')",
        watch_id,
        failed_execution_id
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to check for a successful watch run: {e}"))
    })?;
    Ok(rows.into_iter().any(|row| {
        let real_success = row.status == "success"
            || (row.llm_mode.is_some()
                && row.agent_response.as_deref() != Some(LLM_NOT_CONFIGURED_SKIP_REASON));
        real_success && row.completed_at >= failed_run_started_at
    }))
}

/// Clear a pending second try and restore the normal next scheduled run.
///
/// Called when a retry itself fails (a failed retry is terminal and must not
/// leave a third try queued). If the pending retry pulled `next_run_at`
/// forward, restoring the normal schedule prevents an off-schedule extra run.
pub async fn clear_pending_retry(db: &DbPool, watch_id: &str) -> Result<()> {
    #[derive(sqlx::FromRow)]
    struct State {
        schedule: String,
        timezone: Option<String>,
    }
    let bool_true = sql_compat::bool_true(db.is_postgres());
    let bool_false = sql_compat::bool_false(db.is_postgres());
    let fetch_sql = format!(
        "SELECT schedule, timezone FROM watches \
         WHERE watch_id = $1 AND retry_pending = {bool_true}"
    );
    let state = kyomi_core::db_fetch_optional!(
        db,
        State,
        sqlx::AssertSqlSafe(fetch_sql),
        watch_id
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to load the pending watch retry: {e}"))
    })?;
    let Some(state) = state else {
        return Ok(());
    };
    let next = calculate_next_run_in_timezone(&state.schedule, state.timezone.as_deref())?;
    let sql = format!(
        "UPDATE watches SET next_run_at = $1, retry_pending = {bool_false} \
         WHERE watch_id = $2 AND retry_pending = {bool_true}"
    );
    kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), next, watch_id).map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to clear the pending watch retry: {e}"))
    })?;
    Ok(())
}

// ─── Search watches ─────────────────────────────────────────────────────────

/// Search a user's own watches within a workspace by name and prompt.
///
/// Watches are strictly private to their creator — there is no sharing
/// model. Filters to `created_by = user_id` so a caller never receives
/// another member's watches. If `query` is `None` or empty, returns all of
/// the caller's watches sorted by `created_at DESC`. Otherwise, performs
/// ILIKE search on `name` and `prompt`.
pub async fn search_watches(
    db: &DbPool,
    workspace_id: &str,
    user_id: &str,
    query: Option<&str>,
    limit: i64,
) -> Result<Vec<kyomi_core::models::Watch>> {
    let is_pg = db.is_postgres();
    let has_query = query.is_some_and(|q| !q.trim().is_empty());

    let sql = if has_query {
        format!(
            r#"
            SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode,
                   datasource_hints, queries, alert_emails,
                   alert_emails_enabled, enabled, last_run_at, last_run_status,
                   next_run_at, created_at, updated_at
            FROM watches
            WHERE workspace_id = $1
              AND created_by = $3
              AND ({name_like} OR {prompt_like})
            ORDER BY created_at DESC
            LIMIT $2
            "#,
            name_like = sql_compat::ilike(is_pg, "name", "'%' || $4 || '%'"),
            prompt_like = sql_compat::ilike(is_pg, "prompt", "'%' || $4 || '%'"),
        )
    } else {
        r#"
        SELECT watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode,
               datasource_hints, queries, alert_emails,
               alert_emails_enabled, enabled, last_run_at, last_run_status,
               next_run_at, created_at, updated_at
        FROM watches
        WHERE workspace_id = $1
          AND created_by = $3
        ORDER BY created_at DESC
        LIMIT $2
        "#
        .to_string()
    };

    // Dynamic SQL — bind chain varies based on has_query. Placeholder order
    // is fixed across both branches: $1=workspace_id, $2=limit,
    // $3=user_id, and (has_query only) $4=query.
    let watches = kyomi_core::db_with_pool!(db, |p| {
        let mut q = sqlx::query_as::<_, kyomi_core::models::Watch>(sqlx::AssertSqlSafe(sql))
            .bind(workspace_id)
            .bind(limit)
            .bind(user_id);
        if let (true, Some(query_str)) = (has_query, query) {
            q = q.bind(query_str.trim());
        }
        q.fetch_all(p).await
    })
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to search watches: {e}"))
    })?;

    Ok(watches)
}

// ─── Unread alerts count ────────────────────────────────────────────────────

/// Count unread, non-deleted alerts for a workspace (for sidebar badge).
///
/// Filters directly on `watch_executions.created_by` — a denormalized
/// snapshot of the parent watch's owner (see `watch_name`/`mode`/
/// `workspace_id` for the same pattern). `watch_id` is `ON DELETE SET NULL`,
/// so a join back to `watches` would silently drop alerts once the parent
/// watch is deleted. Watches are strictly private, no admin/owner bypass.
pub async fn get_unread_alerts_count(
    db: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> Result<i64> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        SELECT COUNT(*)
        FROM watch_executions we
        WHERE we.workspace_id = $1
          AND we.created_by = $2
          AND we.alert_triggered = {true_val}
          AND we.read_at IS NULL
          AND we.deleted_at IS NULL
        "#,
        true_val = sql_compat::bool_true(is_pg),
    );

    let count: i64 = kyomi_core::db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql), workspace_id, user_id)
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to count unread alerts: {e}"))
        })?;

    Ok(count)
}

// ─── Alerts history ────────────────────────────────────────────────────────

/// Get alerts history (paginated, with total count).
///
/// Filters to alert_triggered=true executions owned by `user_id` via the
/// denormalized `watch_executions.created_by` snapshot column — not a join
/// to `watches`, since `watch_id` is `ON DELETE SET NULL` and a join would
/// silently drop alerts once the parent watch is deleted. Alerts are
/// strictly private to whoever owns the watch. Optionally filters by
/// watch_id. Returns `(executions, total_count)` for pagination.
pub async fn get_alerts_history(
    db: &DbPool,
    workspace_id: &str,
    watch_id: Option<&str>,
    limit: i64,
    offset: i64,
    include_deleted: bool,
    user_id: &str,
) -> Result<(Vec<kyomi_core::models::WatchExecution>, i64)> {
    let is_pg = db.is_postgres();
    let true_val = sql_compat::bool_true(is_pg);

    let deleted_filter = if include_deleted {
        ""
    } else {
        "AND we.deleted_at IS NULL"
    };

    // COUNT query — $1 (workspace_id), $2 (user_id), optionally $3 (watch_id)
    let count_watch_filter = if watch_id.is_some() {
        "AND we.watch_id = $3"
    } else {
        ""
    };

    let count_sql = format!(
        r#"
        SELECT COUNT(*)
        FROM watch_executions we
        WHERE we.workspace_id = $1
          AND we.created_by = $2
          AND we.alert_triggered = {true_val}
          {deleted_filter}
          {count_watch_filter}
        "#
    );

    // Dynamic SQL — bind chain varies based on watch_id
    let total_count: i64 = kyomi_core::db_with_pool!(db, |p| {
        if let Some(wid) = watch_id {
            sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
                .bind(workspace_id)
                .bind(user_id)
                .bind(wid)
                .fetch_one(p)
                .await
        } else {
            sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
                .bind(workspace_id)
                .bind(user_id)
                .fetch_one(p)
                .await
        }
    })
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to count alerts: {e}")))?;

    // SELECT query — $1 (workspace_id), $2 (user_id), $3 (limit), $4 (offset),
    // optionally $5 (watch_id)
    let select_watch_filter = if watch_id.is_some() {
        "AND we.watch_id = $5"
    } else {
        ""
    };

    let select_sql = format!(
        r#"
        SELECT we.id, we.watch_id, we.watch_name, we.mode, we.workspace_id, we.session_id,
               we.started_at, we.completed_at, we.status, we.agent_response, we.error_message,
               we.input_tokens, we.output_tokens, we.cost_estimate, we.execution_trace,
               we.alert_triggered, we.notification_id, we.read_at, we.deleted_at, we.deleted_by,
               we.created_by
        FROM watch_executions we
        WHERE we.workspace_id = $1
          AND we.created_by = $2
          AND we.alert_triggered = {true_val}
          {deleted_filter}
          {select_watch_filter}
        ORDER BY we.started_at DESC, we.id DESC
        LIMIT $3 OFFSET $4
        "#
    );

    // Dynamic SQL — bind chain varies based on watch_id
    let executions = kyomi_core::db_with_pool!(db, |p| {
        if let Some(wid) = watch_id {
            sqlx::query_as::<_, kyomi_core::models::WatchExecution>(sqlx::AssertSqlSafe(select_sql))
                .bind(workspace_id)
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .bind(wid)
                .fetch_all(p)
                .await
        } else {
            sqlx::query_as::<_, kyomi_core::models::WatchExecution>(sqlx::AssertSqlSafe(select_sql))
                .bind(workspace_id)
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(p)
                .await
        }
    })
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to fetch alerts: {e}")))?;

    Ok((executions, total_count))
}

/// How many of `user_id`'s alerts are listed before this one by
/// `get_alerts_history` with no watch filter and deleted alerts hidden, so a
/// link can open the page that holds it. `None` when there is no such alert:
/// it does not exist, is deleted, or is not this person's in this workspace.
pub async fn get_alert_position(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<Option<i64>> {
    let true_val = sql_compat::bool_true(db.is_postgres());
    let sql = format!(
        r#"
        SELECT COUNT(newer.id)
        FROM watch_executions target
        LEFT JOIN watch_executions newer
          ON newer.workspace_id = target.workspace_id
         AND newer.created_by = target.created_by
         AND newer.alert_triggered = {true_val}
         AND newer.deleted_at IS NULL
         AND (newer.started_at > target.started_at
              OR (newer.started_at = target.started_at AND newer.id > target.id))
        WHERE target.id = $1
          AND target.workspace_id = $2
          AND target.created_by = $3
          AND target.alert_triggered = {true_val}
          AND target.deleted_at IS NULL
        GROUP BY target.id
        "#
    );
    kyomi_core::db_with_pool!(db, |p| {
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
            .bind(execution_id)
            .bind(workspace_id)
            .bind(user_id)
            .fetch_optional(p)
            .await
    })
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to locate alert: {e}")))
}

// ─── Alert lifecycle ────────────────────────────────────────────────────────

/// Mark an alert as read (set `read_at` to now).
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204) — the same
/// denormalized-column pattern used by `get_alerts_history` /
/// `get_execution_by_id_only`. A non-owner's call zero-rows-affects
/// silently rather than erroring: this matches the pre-existing
/// already-read no-op behaviour and is the enumeration-safe outcome (an
/// error here would double as an oracle for which `execution_id`s exist).
pub async fn mark_alert_read(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<()> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        UPDATE watch_executions
        SET read_at = {now}
        WHERE id = $1
          AND workspace_id = $2
          AND created_by = $3
          AND alert_triggered = {true_val}
          AND read_at IS NULL
        "#,
        now = sql_compat::now(is_pg),
        true_val = sql_compat::bool_true(is_pg),
    );

    let result = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), execution_id, workspace_id, user_id)
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to mark alert read: {e}"))
        })?;

    if result.rows_affected() > 0 {
        tracing::info!(execution_id, "Alert marked as read");
    }
    Ok(())
}

/// Mark an alert as unread (clear `read_at`).
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204) — see
/// `mark_alert_read` doc comment for the zero-rows-affected rationale.
pub async fn mark_alert_unread(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<()> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        UPDATE watch_executions
        SET read_at = NULL
        WHERE id = $1
          AND workspace_id = $2
          AND created_by = $3
          AND alert_triggered = {true_val}
          AND read_at IS NOT NULL
        "#,
        true_val = sql_compat::bool_true(is_pg),
    );

    let result = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), execution_id, workspace_id, user_id)
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to mark alert unread: {e}"))
        })?;

    if result.rows_affected() > 0 {
        tracing::info!(execution_id, "Alert marked as unread");
    }
    Ok(())
}

/// Soft-delete an alert (set `deleted_at` and `deleted_by`).
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204). Previously
/// `user_id` was bound only for the `deleted_by` audit column and did not
/// gate the `WHERE` clause, so any workspace member could soft-delete
/// another member's alert by guessing its (sequential) `execution_id`.
/// Zero rows affected still returns `NotFound`, matching the pre-existing
/// contract — a non-owner now lands there naturally, which is exactly
/// right (never `Forbidden`, which would confirm the row exists).
pub async fn delete_alert(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<()> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        UPDATE watch_executions
        SET deleted_at = {now}, deleted_by = $3
        WHERE id = $1
          AND workspace_id = $2
          AND created_by = $3
          AND alert_triggered = {true_val}
        "#,
        now = sql_compat::now(is_pg),
        true_val = sql_compat::bool_true(is_pg),
    );

    let result = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), execution_id, workspace_id, user_id)
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to delete alert: {e}"))
        })?;

    if result.rows_affected() == 0 {
        return Err(kyomi_core::Error::NotFound(format!(
            "Alert execution {execution_id} not found"
        )));
    }

    tracing::info!(execution_id, user_id = %user_id, "Alert deleted");
    Ok(())
}

/// Restore a soft-deleted alert (clear `deleted_at` and `deleted_by`).
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204) — see
/// `delete_alert` doc comment for the `NotFound`-on-zero-rows rationale.
pub async fn restore_alert(
    db: &DbPool,
    execution_id: i32,
    workspace_id: &str,
    user_id: &str,
) -> Result<()> {
    let is_pg = db.is_postgres();
    let sql = format!(
        r#"
        UPDATE watch_executions
        SET deleted_at = NULL, deleted_by = NULL
        WHERE id = $1
          AND workspace_id = $2
          AND created_by = $3
          AND alert_triggered = {true_val}
        "#,
        true_val = sql_compat::bool_true(is_pg),
    );

    let result = kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), execution_id, workspace_id, user_id)
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to restore alert: {e}"))
        })?;

    if result.rows_affected() == 0 {
        return Err(kyomi_core::Error::NotFound(format!(
            "Alert execution {execution_id} not found"
        )));
    }

    tracing::info!(execution_id, "Alert restored");
    Ok(())
}

// ─── Bulk operations ────────────────────────────────────────────────────────

/// Soft-delete multiple alerts at once. Returns the number of rows affected.
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204). Previously
/// `user_id` was bound only for the `deleted_by` audit column and did not
/// gate the `WHERE` clause, so any workspace member could soft-delete
/// another member's alerts by guessing their (sequential) `execution_id`s
/// — this was in fact a more convenient attack surface than the
/// single-alert `delete_alert`, since a whole ID range could be swept in
/// one call.
///
/// The returned count reflects only rows the caller actually owns —
/// non-owned ids in the batch are silently filtered out by the `WHERE`
/// clause, not treated as an error. This is deliberate: a mixed batch is
/// the normal shape for a UI "select all" action (a user's own alerts
/// mixed with, say, a stale client-side selection), not an attack, and
/// failing the whole batch on a single non-owned id would be a worse user
/// experience for no security benefit. Callers must not treat
/// `count < execution_ids.len()` as an error condition.
pub async fn bulk_delete_alerts(
    db: &DbPool,
    execution_ids: &[i32],
    workspace_id: &str,
    user_id: &str,
) -> Result<u64> {
    if execution_ids.is_empty() {
        return Ok(0);
    }

    let is_pg = db.is_postgres();

    // Build a parameterized IN clause
    let placeholders: Vec<String> = (0..execution_ids.len())
        .map(|i| format!("${}", i + 3)) // $1 = workspace_id, $2 = user_id
        .collect();

    let sql = format!(
        r#"
        UPDATE watch_executions
        SET deleted_at = {now}, deleted_by = $2
        WHERE id IN ({ids})
          AND workspace_id = $1
          AND created_by = $2
          AND alert_triggered = {true_val}
          AND deleted_at IS NULL
        "#,
        now = sql_compat::now(is_pg),
        ids = placeholders.join(", "),
        true_val = sql_compat::bool_true(is_pg),
    );

    // Dynamic SQL with variable-length bind chain — identical for both backends.
    let count = kyomi_core::db_with_pool!(db, |p| {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(workspace_id).bind(user_id);
        for id in execution_ids {
            query = query.bind(id);
        }
        query.execute(p).await.map(|r| r.rows_affected())
    })
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to bulk delete alerts: {e}"))
    })?;

    tracing::info!(count, "Bulk deleted alerts");
    Ok(count)
}

/// Mark multiple alerts as read at once. Returns the number of rows affected.
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204) — see
/// `bulk_delete_alerts` doc comment for the mixed-batch-count rationale:
/// non-owned ids are silently filtered out, not treated as an error, so
/// callers must not treat `count < execution_ids.len()` as an error
/// condition.
pub async fn bulk_mark_alerts_read(
    db: &DbPool,
    execution_ids: &[i32],
    workspace_id: &str,
    user_id: &str,
) -> Result<u64> {
    if execution_ids.is_empty() {
        return Ok(0);
    }

    let is_pg = db.is_postgres();

    let placeholders: Vec<String> = (0..execution_ids.len())
        .map(|i| format!("${}", i + 3)) // $1 = workspace_id, $2 = user_id
        .collect();

    let sql = format!(
        r#"
        UPDATE watch_executions
        SET read_at = {now}
        WHERE id IN ({ids})
          AND workspace_id = $1
          AND created_by = $2
          AND alert_triggered = {true_val}
          AND read_at IS NULL
        "#,
        now = sql_compat::now(is_pg),
        ids = placeholders.join(", "),
        true_val = sql_compat::bool_true(is_pg),
    );

    // Dynamic SQL with variable-length bind chain — identical for both backends.
    let count = kyomi_core::db_with_pool!(db, |p| {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(workspace_id).bind(user_id);
        for id in execution_ids {
            query = query.bind(id);
        }
        query.execute(p).await.map(|r| r.rows_affected())
    })
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to bulk mark alerts read: {e}"))
    })?;

    tracing::info!(count, "Bulk marked alerts as read");
    Ok(count)
}

/// Mark multiple alerts as unread at once. Returns the number of rows affected.
///
/// Owner-scoped on `watch_executions.created_by` (KYO-204) — see
/// `bulk_delete_alerts` doc comment for the mixed-batch-count rationale:
/// non-owned ids are silently filtered out, not treated as an error, so
/// callers must not treat `count < execution_ids.len()` as an error
/// condition.
pub async fn bulk_mark_alerts_unread(
    db: &DbPool,
    execution_ids: &[i32],
    workspace_id: &str,
    user_id: &str,
) -> Result<u64> {
    if execution_ids.is_empty() {
        return Ok(0);
    }

    let is_pg = db.is_postgres();

    let placeholders: Vec<String> = (0..execution_ids.len())
        .map(|i| format!("${}", i + 3)) // $1 = workspace_id, $2 = user_id
        .collect();

    let sql = format!(
        r#"
        UPDATE watch_executions
        SET read_at = NULL
        WHERE id IN ({ids})
          AND workspace_id = $1
          AND created_by = $2
          AND alert_triggered = {true_val}
          AND read_at IS NOT NULL
        "#,
        ids = placeholders.join(", "),
        true_val = sql_compat::bool_true(is_pg),
    );

    // Dynamic SQL with variable-length bind chain — identical for both backends.
    let count = kyomi_core::db_with_pool!(db, |p| {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(workspace_id).bind(user_id);
        for id in execution_ids {
            query = query.bind(id);
        }
        query.execute(p).await.map(|r| r.rows_affected())
    })
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to bulk mark alerts unread: {e}"))
    })?;

    tracing::info!(count, "Bulk marked alerts as unread");
    Ok(count)
}

// ─── Thinking trace of an execution ──────────────────────────────────────────

/// Thinking events of an execution with the id of the assistant message they
/// are saved on (KYO-976) — the id `get_thinking_event_detail` needs to fetch
/// full reasoning texts. `message_id` is `None` only for old executions whose
/// events were stored on `execution_trace`: they have no message row.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionThinkingEvents {
    pub message_id: Option<String>,
    pub events: Vec<serde_json::Value>,
}

/// The first assistant message of `session_id` that carries thinking events
/// (the selection rule this code has always used).
///
/// `chat_service::get_session_messages` filters only on `session_id`, so the
/// caller must already have authorised access to the session (see the notes
/// in [`create_chat_session_from_alert`]).
pub async fn load_session_thinking_trace(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
) -> Result<Option<ExecutionThinkingEvents>> {
    let messages = chat_service::get_session_messages(db, encryption_key, session_id, 1000).await?;
    Ok(messages
        .into_iter()
        .find(|m| m.message_type == "assistant" && !m.thinking_events.is_empty())
        .map(|m| ExecutionThinkingEvents {
            message_id: Some(m.message_id),
            events: m.thinking_events,
        }))
}

/// Events that old executions stored on `execution_trace` (they have no
/// message row, so no full texts). `Some` whenever `events` is an array, even
/// an empty one.
fn legacy_trace_events(
    execution: &kyomi_core::models::WatchExecution,
) -> Option<Vec<serde_json::Value>> {
    execution
        .execution_trace
        .as_ref()
        .and_then(|t| t.get("events"))
        .and_then(|e| e.as_array())
        .cloned()
}

/// Load the thinking events of `execution` (already authorised by the
/// caller). Errors loading the session's messages are returned, not hidden.
pub async fn get_execution_thinking_events(
    db: &DbPool,
    encryption_key: &[u8; 32],
    execution: &kyomi_core::models::WatchExecution,
) -> Result<ExecutionThinkingEvents> {
    if let Some(session_id) = &execution.session_id
        && let Some(trace) = load_session_thinking_trace(db, encryption_key, session_id).await?
    {
        return Ok(trace);
    }

    let events = legacy_trace_events(execution).unwrap_or_default();
    Ok(ExecutionThinkingEvents { message_id: None, events })
}

// ─── Alert → Chat orchestration ───────────────────────────────────────────────

/// Create a new chat session seeded with the context and results from a watch
/// alert execution.
///
/// Extracts watch metadata, thinking events, and agent state from the execution
/// record, creates a new `"chat"` session, stores the user/assistant message
/// pair, and persists the restored agent state so the user can continue the
/// conversation where the watch left off.
///
/// Returns the new `session_id`.
pub async fn create_chat_session_from_alert(
    db: &DbPool,
    encryption_key: &[u8; 32],
    user_id: &str,
    workspace_id: &str,
    execution_id: i32,
) -> Result<String> {
    // 1. Get the execution (works even if the watch has been deleted).
    // Owner-gated on watch_executions.created_by (KYO-179) — this is the
    // sole authorization check for the whole function. Everything below
    // (watch_name, alert_title, watch_prompt, agent_response, and the
    // session_id used to pull thinking_events in step 4) is derived from
    // this `execution` row, so gating it here closes the leak for the rest
    // of the function. A non-owner's execution_id gets NotFound, never
    // Forbidden — execution_id is a sequential integer and trivially
    // enumerable, so a Forbidden would confirm the row exists.
    let execution = get_execution_by_id_only(db, execution_id, workspace_id, user_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("Alert not found".into()))?;

    if !execution.alert_triggered {
        return Err(kyomi_core::Error::BadRequest(
            "This execution did not trigger an alert".into(),
        ));
    }

    // 2. Extract watch context from the execution trace.
    let watch_name = execution
        .watch_name
        .as_deref()
        .unwrap_or("Deleted Watch");

    let mut watch_prompt: Option<String> = None;
    let mut alert_title: Option<String> = None;

    if let Some(obj) = execution
        .execution_trace
        .as_ref()
        .and_then(|t| t.as_object())
    {
        watch_prompt = obj
            .get("watch_prompt")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        alert_title = obj
            .get("alert_title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
    }

    // 3. Fallback: fetch from the live watch when the trace lacks a prompt.
    if let (None, Some(wid)) = (&watch_prompt, &execution.watch_id) {
        let watch = get_watch(db, wid, workspace_id, user_id).await?;
        watch_prompt = watch.map(|w| w.prompt);
    }

    let watch_prompt = watch_prompt.unwrap_or_else(|| "(Watch has been deleted)".to_string());

    // 4. Load thinking events from the execution's session messages.
    //
    // chat_service::get_session_messages() filters only on `session_id` —
    // it has no user/owner scoping of its own. That is safe here ONLY
    // because `session_id` is read from `execution`, and `execution` was
    // already fetched through the owner-gated `get_execution_by_id_only`
    // above: a non-owner never reaches this line (the function returns
    // NotFound in step 1), so `session_id` can never belong to another
    // user's execution. If this session_id is ever sourced from anywhere
    // other than the gated `execution` row, it must get its own ownership
    // check — do not assume get_session_messages is safe on its own.
    let mut thinking_events: Option<serde_json::Value> = None;
    // The source assistant message, whose full-text details are copied to the
    // new message in step 8 so "more" keeps working in the continued chat.
    let mut source_message_id: Option<String> = None;

    if let Some(ref session_id) = execution.session_id {
        match load_session_thinking_trace(db, encryption_key, session_id).await {
            Ok(Some(trace)) => {
                thinking_events = Some(serde_json::Value::Array(trace.events));
                source_message_id = trace.message_id;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("Failed to load thinking events from session: {e}");
            }
        }
    }

    // Fallback for old executions that stored events in execution_trace.
    if thinking_events.is_none()
        && let Some(events) = legacy_trace_events(&execution)
    {
        thinking_events = Some(serde_json::Value::Array(events));
    }

    // 5. Load agent_state from the execution trace.
    let mut agent_state: Option<serde_json::Value> = None;
    if let Some(obj) = execution
        .execution_trace
        .as_ref()
        .and_then(|t| t.as_object())
    {
        agent_state = obj.get("agent_state").cloned();
    }

    // 6. Create the new chat session.
    let session_id = uuid::Uuid::new_v4().to_string();
    let title = format!(
        "Alert: {}",
        alert_title.as_deref().unwrap_or(watch_name)
    );

    chat_service::create_session_with_id(
        db,
        user_id,
        workspace_id,
        &session_id,
        Some(&title),
        "chat",
        None,
    )
    .await?;

    // 7. Add the "user" message representing the monitored prompt.
    let user_message = format!("Monitor: {watch_name}\n\n{watch_prompt}");
    chat_service::add_message(
        db,
        encryption_key,
        &session_id,
        "user",
        &user_message,
        None,
        None,
        None,
        None, // message_source
        Some(user_id),
        None,
        None,
        None,
        chat_service::MessageStatus::Complete,
    )
    .await?;

    // 8. Add the "assistant" message with the alert response and thinking events.
    let metadata = thinking_events
        .as_ref()
        .map(|events| serde_json::json!({ "thinking_events": events }));

    // Created together with the copied full reasoning texts (same workspace
    // key, so the ciphertext is copied as is), in one transaction.
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    chat_service::add_assistant_message_with_thinking_details(
        db,
        encryption_key,
        &session_id,
        &assistant_message_id,
        execution.agent_response.as_deref().unwrap_or(""),
        metadata.as_ref(),
        source_message_id.as_deref(),
    )
    .await?;

    // 9. Persist agent state so the user can continue where the watch left off.
    if let Some(mut state_val) = agent_state {
        // Remove the watch-specific system prompt from the carried-over agent state.
        if let Some(messages) = state_val.get_mut("messages").and_then(|m| m.as_array_mut()) {
            let is_system = messages
                .first()
                .and_then(|f| f.get("role"))
                .and_then(|r| r.as_str())
                == Some("system");

            if is_system {
                messages.remove(0);

                // Adjust compaction index after system prompt removal.
                if let Some(idx_val) = state_val
                    .get("messages_since_compaction_index")
                    .and_then(|v| v.as_i64())
                    .filter(|&v| v > 0)
                {
                    state_val["messages_since_compaction_index"] =
                        serde_json::json!(std::cmp::max(0, idx_val - 1));
                }
            }
        }

        state_val["timestamp"] = serde_json::json!(Utc::now().to_rfc3339());

        let config = serde_json::json!({ "agent_state": state_val });
        if let Err(e) = chat_service::update_session(db, &session_id, None, None, Some(&config))
            .await
        {
            tracing::error!(
                "Failed to save agent_state for session {session_id}: {e}"
            );
        }
    } else {
        // Fallback for old executions without agent_state.
        let fallback_state = serde_json::json!({
            "version": "2.0",
            "timestamp": Utc::now().to_rfc3339(),
            "messages": [
                {"role": "user", "content": user_message},
                {"role": "assistant", "content": execution.agent_response.as_deref().unwrap_or("")},
            ],
            "global_iteration": 1,
            "compacted_summary": null,
            "messages_since_compaction_index": 0,
            "config": {
                "max_iterations": 25,
            }
        });

        let config = serde_json::json!({ "agent_state": fallback_state });
        if let Err(e) = chat_service::update_session(db, &session_id, None, None, Some(&config))
            .await
        {
            tracing::error!(
                "Failed to save fallback agent_state for session {session_id}: {e}"
            );
        }
    }

    Ok(session_id)
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn instant(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    #[test]
    fn standard_weekday_occurrences_use_fixed_utc_dates() {
        let after = instant("2026-10-03T00:00:00Z"); // Saturday
        for (field, expected) in [
            ("0", "2026-10-04T09:00:00Z"),
            ("7", "2026-10-04T09:00:00Z"),
            ("1", "2026-10-05T09:00:00Z"),
            ("1-5", "2026-10-05T09:00:00Z"),
            ("5-7", "2026-10-03T09:00:00Z"),
            ("*", "2026-10-03T09:00:00Z"),
            ("*/2", "2026-10-03T09:00:00Z"),
            ("1-7/2", "2026-10-04T09:00:00Z"),
        ] {
            let expression = format!("0 9 * * {field}");
            assert_eq!(parse_schedule(&expression).unwrap(), expression);
            assert_eq!(
                calculate_next_run_after(&expression, after).unwrap(),
                instant(expected),
                "{field}"
            );
        }
        // UI Monday 09:00 at UTC+10 emits Sunday 23:00 UTC.
        assert_eq!(
            calculate_next_run_after("0 23 * * 0", after).unwrap(),
            instant("2026-10-04T23:00:00Z")
        );
        let schedule = library_schedule("0 9 * * 0,1,7").unwrap();
        let dates = schedule.after(&after).take(4).collect::<Vec<_>>();
        assert_eq!(
            dates,
            [
                "2026-10-04T09:00:00Z",
                "2026-10-05T09:00:00Z",
                "2026-10-11T09:00:00Z",
                "2026-10-12T09:00:00Z"
            ]
            .map(instant)
        );
        assert_eq!(
            calculate_next_run_after("30 14 15 11 *", after).unwrap(),
            instant("2026-11-15T14:30:00Z")
        );
    }

    #[test]
    fn errors_identify_submitted_five_field_expression() {
        for expression in [
            "0 9 * * 8",
            "0 9 * * 1-8",
            "0 9 * * */0",
            "0 9 * * 1,",
            "60 9 * * 0",
            "0 9 * *",
            "0 9 * * MON",
        ] {
            let error = parse_schedule(expression).unwrap_err();
            let err = error.user_message();
            assert!(err.contains(expression), "{err}");
            assert!(err.contains("5 fields"), "{err}");
            assert_eq!(
                err,
                calculate_next_run_after(expression, instant("2026-10-03T00:00:00Z"))
                    .unwrap_err()
                    .user_message()
            );
        }
        assert_eq!(format_days_of_week("7"), "Sunday");
        assert_eq!(format_days_of_week("0,7"), "Sunday");
        assert_eq!(format_days_of_week("0-4"), "Sun, Mon, Tue, Wed and Thu");
        assert_eq!(format_days_of_week("*/2"), "Sun, Tue, Thu and Sat");
    }

    // ── generate_watch_id ───────────────────────────────────────────────

    #[test]
    fn test_generate_watch_id() {
        let id = generate_watch_id();
        assert!(id.starts_with("watch-"), "should start with 'watch-': {id}");
        // "watch-" (6) + UUID (36) = 42
        assert_eq!(id.len(), 42, "watch ID should be 42 chars: {id}");

        // Each call produces a unique ID
        let id2 = generate_watch_id();
        assert_ne!(id, id2, "IDs should be unique");
    }

    // ── parse_schedule ──────────────────────────────────────────────────

    #[test]
    fn test_parse_schedule_valid() {
        assert_eq!(parse_schedule("0 9 * * *").unwrap(), "0 9 * * *");
        assert_eq!(parse_schedule("*/5 * * * *").unwrap(), "*/5 * * * *");
        assert_eq!(parse_schedule("0 0 1 * *").unwrap(), "0 0 1 * *");
        assert_eq!(parse_schedule("30 14 * * 1-5").unwrap(), "30 14 * * 1-5");
    }

    #[test]
    fn test_parse_schedule_trims_whitespace() {
        assert_eq!(parse_schedule("  0 9 * * *  ").unwrap(), "0 9 * * *");
    }

    #[test]
    fn test_parse_schedule_invalid_too_few_fields() {
        let result = parse_schedule("0 9 *");
        assert!(result.is_err(), "3 fields should fail");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("5 fields"), "error should mention 5 fields: {err}");
    }

    #[test]
    fn test_parse_schedule_invalid_too_many_fields() {
        let result = parse_schedule("0 9 * * * *");
        assert!(result.is_err(), "6 fields should fail");
    }

    #[test]
    fn test_parse_schedule_invalid_values() {
        // Minute 60 is out of range
        let result = parse_schedule("60 * * * *");
        assert!(result.is_err(), "minute 60 should fail");

        // Hour 25 is out of range
        let result = parse_schedule("0 25 * * *");
        assert!(result.is_err(), "hour 25 should fail");
    }

    #[test]
    fn test_parse_schedule_invalid_characters() {
        let result = parse_schedule("0 9 * * MON");
        assert!(result.is_err(), "alpha characters should fail");
    }

    // ── describe_cron ───────────────────────────────────────────────────

    #[test]
    fn test_describe_cron_common_patterns() {
        assert_eq!(describe_cron("0 9 * * *"), "Daily at 9:00 AM UTC");
        assert_eq!(describe_cron("0 * * * *"), "Every hour");
        assert_eq!(describe_cron("0 9 * * 1"), "Weekly on Monday at 9:00 AM UTC");
        assert_eq!(describe_cron("0 0 1 * *"), "Monthly on the 1st at midnight UTC");
        assert_eq!(describe_cron("*/5 * * * *"), "Every 5 minutes");
        assert_eq!(describe_cron("*/15 * * * *"), "Every 15 minutes");
    }

    #[test]
    fn test_describe_cron_complex() {
        assert_eq!(
            describe_cron("30 14 * * 1-5"),
            "Weekdays at 2:30 PM UTC"
        );
        assert_eq!(
            describe_cron("0 22 * * *"),
            "Daily at 10:00 PM UTC"
        );
        assert_eq!(
            describe_cron("0 0 15 * *"),
            "Monthly on the 15th at 12:00 AM UTC"
        );
    }

    // ── validate_watch_name ─────────────────────────────────────────────

    #[test]
    fn test_validate_watch_name_too_short() {
        assert!(validate_watch_name("ab").is_err());
        assert!(validate_watch_name("").is_err());
    }

    #[test]
    fn test_validate_watch_name_too_long() {
        let long_name = "x".repeat(256);
        assert!(validate_watch_name(&long_name).is_err());
    }

    #[test]
    fn test_validate_watch_name_valid() {
        assert!(validate_watch_name("abc").is_ok());
        assert!(validate_watch_name("Daily Sales Monitor").is_ok());
        assert!(validate_watch_name(&"x".repeat(255)).is_ok());
    }

    // ── validate_watch_mode ─────────────────────────────────────────────

    #[test]
    fn test_validate_watch_mode_valid() {
        assert!(validate_watch_mode("alert").is_ok());
        assert!(validate_watch_mode("report").is_ok());
    }

    #[test]
    fn test_validate_watch_mode_invalid() {
        assert!(validate_watch_mode("monitor").is_err());
        assert!(validate_watch_mode("").is_err());
        assert!(validate_watch_mode("Alert").is_err()); // case-sensitive
    }

    // ── validate_prompt_length ──────────────────────────────────────────

    #[test]
    fn test_validate_prompt_too_short() {
        assert!(validate_prompt_length("short").is_err());
        assert!(validate_prompt_length("123456789").is_err()); // 9 chars
    }

    #[test]
    fn test_validate_prompt_valid() {
        assert!(validate_prompt_length("1234567890").is_ok()); // exactly 10
        assert!(validate_prompt_length("Check if revenue drops more than 10%").is_ok());
    }

    // ── calculate_next_run ──────────────────────────────────────────────

    #[test]
    fn test_calculate_next_run() {
        let next = calculate_next_run("0 9 * * *").unwrap();
        assert!(next > Utc::now(), "next run should be in the future");
    }

    #[test]
    fn test_calculate_next_run_invalid() {
        let result = calculate_next_run("invalid");
        assert!(result.is_err());
    }
}

// ─── Contract tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod contract_tests {
    use super::*;

    // ── Cron edge cases ─────────────────────────────────────────────────

    #[test]
    fn parse_every_minute_schedule() {
        assert_eq!(parse_schedule("* * * * *").unwrap(), "* * * * *");
    }

    #[test]
    fn parse_yearly_schedule() {
        // 0 0 1 1 * = midnight, January 1st
        assert_eq!(parse_schedule("0 0 1 1 *").unwrap(), "0 0 1 1 *");
    }

    #[test]
    fn parse_specific_day_of_week() {
        // Every Sunday at 9am (standard cron uses 0 or 7 = Sunday)
        assert_eq!(parse_schedule("0 9 * * 7").unwrap(), "0 9 * * 7");
        // Every Friday at 5pm
        assert_eq!(parse_schedule("0 17 * * 5").unwrap(), "0 17 * * 5");
    }

    #[test]
    fn parse_schedule_with_comma_list() {
        // At minute 0 and 30 of every hour
        assert_eq!(parse_schedule("0,30 * * * *").unwrap(), "0,30 * * * *");
    }

    #[test]
    fn parse_schedule_with_step_in_hour() {
        // Every 2 hours
        assert_eq!(parse_schedule("0 */2 * * *").unwrap(), "0 */2 * * *");
    }

    // ── describe_cron additional patterns ────────────────────────────────

    #[test]
    fn describe_cron_every_minute() {
        assert_eq!(describe_cron("* * * * *"), "Every minute");
    }

    #[test]
    fn describe_cron_every_30_minutes() {
        assert_eq!(describe_cron("*/30 * * * *"), "Every 30 minutes");
    }

    #[test]
    fn describe_cron_midnight() {
        assert_eq!(describe_cron("0 0 * * *"), "Daily at midnight UTC");
    }

    #[test]
    fn describe_cron_weekdays_at_3pm() {
        assert_eq!(
            describe_cron("0 15 * * 1-5"),
            "Weekdays at 3:00 PM UTC"
        );
    }

    #[test]
    fn describe_cron_sunday_midnight() {
        assert_eq!(
            describe_cron("0 0 * * 0"),
            "Weekly on Sunday at midnight UTC"
        );
    }

    #[test]
    fn describe_cron_specific_day_of_month() {
        assert_eq!(
            describe_cron("0 12 25 * *"),
            "Monthly on the 25th at 12:00 PM UTC"
        );
    }

    #[test]
    fn describe_cron_returns_raw_for_invalid() {
        assert_eq!(describe_cron("not a cron"), "not a cron");
    }

    // ── Combined validation ─────────────────────────────────────────────

    #[test]
    fn all_validations_pass_for_valid_watch() {
        assert!(validate_watch_name("Daily Sales Monitor").is_ok());
        assert!(validate_prompt_length("Check if revenue drops more than 10%").is_ok());
        assert!(validate_watch_mode("alert").is_ok());
        assert!(parse_schedule("0 9 * * *").is_ok());
    }

    #[test]
    fn all_validations_fail_for_completely_invalid_watch() {
        assert!(validate_watch_name("").is_err());
        assert!(validate_prompt_length("short").is_err());
        assert!(validate_watch_mode("invalid").is_err());
        assert!(parse_schedule("bad cron").is_err());
    }

    #[test]
    fn validate_name_boundary_values() {
        // Exactly at min boundary
        assert!(validate_watch_name("abc").is_ok());
        // Below min boundary
        assert!(validate_watch_name("ab").is_err());
        // Exactly at max boundary
        assert!(validate_watch_name(&"x".repeat(255)).is_ok());
        // Above max boundary
        assert!(validate_watch_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn validate_prompt_boundary_values() {
        // Exactly at min boundary (10 chars)
        assert!(validate_prompt_length("1234567890").is_ok());
        // Below min boundary (9 chars)
        assert!(validate_prompt_length("123456789").is_err());
    }

    #[test]
    fn validate_name_with_only_spaces_fails() {
        // "   " (3 spaces) trimmed is empty, < 3 chars
        assert!(validate_watch_name("   ").is_err());
    }

    #[test]
    fn validate_prompt_with_only_spaces_fails() {
        // 20 spaces trimmed is empty, < 10 chars
        assert!(validate_prompt_length("                    ").is_err());
    }

    // ── Watch ID generation ─────────────────────────────────────────────

    #[test]
    fn watch_id_format_is_consistent() {
        for _ in 0..10 {
            let id = generate_watch_id();
            assert!(id.starts_with("watch-"), "ID should start with 'watch-': {id}");
            assert_eq!(id.len(), 42, "watch ID should be 42 chars: {id}");
        }
    }

    #[test]
    fn watch_ids_are_unique() {
        // UUID v4 collision probability is ~1 in 2^122, so 100 iterations is safe.
        let ids: std::collections::HashSet<String> =
            (0..100).map(|_| generate_watch_id()).collect();
        assert_eq!(ids.len(), 100, "Generated 100 IDs but some were duplicates");
    }

    // ── Next run calculation ────────────────────────────────────────────

    #[test]
    fn next_run_is_always_in_the_future() {
        // The cron library returns the next fire time strictly after the current
        // second, so `next > now` is always true even at exact schedule boundaries.
        let schedules = [
            "0 9 * * *",
            "*/5 * * * *",
            "0 0 1 * *",
            "0 0 * * 7",
            "* * * * *",
        ];
        let now = Utc::now();
        for schedule in &schedules {
            let next = calculate_next_run(schedule).unwrap();
            assert!(
                next > now,
                "Next run for '{schedule}' should be in the future"
            );
        }
    }

    // ── Ordinal suffix ──────────────────────────────────────────────────

    #[test]
    fn ordinal_suffix_correctness() {
        assert_eq!(ordinal_suffix(1), "st");
        assert_eq!(ordinal_suffix(2), "nd");
        assert_eq!(ordinal_suffix(3), "rd");
        assert_eq!(ordinal_suffix(4), "th");
        assert_eq!(ordinal_suffix(11), "th");
        assert_eq!(ordinal_suffix(12), "th");
        assert_eq!(ordinal_suffix(13), "th");
        assert_eq!(ordinal_suffix(21), "st");
        assert_eq!(ordinal_suffix(22), "nd");
        assert_eq!(ordinal_suffix(23), "rd");
        assert_eq!(ordinal_suffix(31), "st");
    }

    // ── format_time edge cases ──────────────────────────────────────────

    #[test]
    fn format_time_noon() {
        assert_eq!(format_time("12", "0"), "at 12:00 PM UTC");
    }

    #[test]
    fn format_time_midnight() {
        assert_eq!(format_time("0", "0"), "at 12:00 AM UTC");
    }

    #[test]
    fn format_time_with_minutes() {
        assert_eq!(format_time("14", "30"), "at 2:30 PM UTC");
    }

    #[test]
    fn format_time_wildcard_hour() {
        assert_eq!(format_time("*", "0"), "at the start of each hour");
    }

    #[test]
    fn format_time_wildcard_both() {
        assert_eq!(format_time("*", "*"), "");
    }

    // ── format_days_of_week edge cases ──────────────────────────────────

    #[test]
    fn format_days_of_week_wildcard() {
        assert_eq!(format_days_of_week("*"), "");
    }

    #[test]
    fn format_days_of_week_single_day() {
        assert_eq!(format_days_of_week("0"), "Sunday");
        assert_eq!(format_days_of_week("1"), "Monday");
        assert_eq!(format_days_of_week("6"), "Saturday");
    }

    #[test]
    fn format_days_of_week_weekdays() {
        assert_eq!(format_days_of_week("1-5"), "Weekdays");
    }

    #[test]
    fn format_days_of_week_list() {
        assert_eq!(format_days_of_week("1,3,5"), "Mon, Wed and Fri");
    }
}

// ─── Watch privacy tests (KYO-177) ───────────────────────────────────────────
//
// Watches and their alert history have no sharing model — they must be
// strictly private to their creator. These are real sqlite-backed
// integration tests (not mocks) covering: sync bootstrap filtering, sync
// delta filtering, alerts-query filtering, and live-broadcast routing.

#[cfg(test)]
mod privacy_tests {
    use super::*;

    use crate::test_support::{seed_two_users_one_workspace, sqlite_pool, test_pool};

    async fn create_test_watch(pool: &DbPool, created_by: &str, name: &str) -> kyomi_core::models::Watch {
        create_watch(
            pool,
            "ws-1",
            created_by,
            name,
            "Check if revenue drops more than 10 percent",
            "0 9 * * *",
            None,
            "alert",
            None,
            None,
            None,
            false,
        )
        .await
        .expect("create watch")
    }

    /// Insert a triggered, unread watch_execution row directly (no service fn
    /// exists for this — `create_execution`/`complete_execution` don't set
    /// `alert_triggered`, so tests build the row by hand like the rest of the
    /// alerts-lifecycle tests in this crate do). Returns the new execution's
    /// `id`, needed by the alert-lifecycle (mark read/unread, delete/restore,
    /// bulk) tests to address the row.
    async fn insert_triggered_alert(pool: &DbPool, watch_id: &str, created_by: &str) -> i32 {
        let sq = match pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        };
        let row: (i32,) = sqlx::query_as(
            "INSERT INTO watch_executions \
             (watch_id, workspace_id, status, alert_triggered, started_at, completed_at, created_by) \
             VALUES ($1, 'ws-1', 'success', 1, datetime('now'), datetime('now'), $2) \
             RETURNING id",
        )
        .bind(watch_id)
        .bind(created_by)
        .fetch_one(sq)
        .await
        .expect("insert triggered alert");
        row.0
    }

    #[tokio::test]
    async fn create_and_update_use_standard_weekdays_and_disabled_state() {
        use chrono::Datelike;
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_watch(
            &pool,
            "ws-1",
            "user-a",
            "Sunday Watch",
            "Report weekly revenue trends",
            "0 23 * * 0",
            None,
            "report",
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(watch.schedule, "0 23 * * 0");
        assert_eq!(watch.next_run_at.unwrap().weekday(), chrono::Weekday::Sun);
        let monday = update_watch(
            &pool,
            &watch.watch_id,
            "ws-1",
            "user-a",
            &WatchUpdate {
                schedule: Some("0 9 * * 1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(monday.schedule, "0 9 * * 1");
        assert_eq!(monday.next_run_at.unwrap().weekday(), chrono::Weekday::Mon);
        let disabled = update_watch(
            &pool,
            &watch.watch_id,
            "ws-1",
            "user-a",
            &WatchUpdate {
                schedule: Some("0 9 * * 7".into()),
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.next_run_at, None);
        let still_disabled = update_watch(
            &pool,
            &watch.watch_id,
            "ws-1",
            "user-a",
            &WatchUpdate {
                schedule: Some("0 9 * * 0".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(still_disabled.next_run_at, None);
        let enabled = toggle_watch(&pool, &watch.watch_id, "ws-1", "user-a", true)
            .await
            .unwrap();
        assert_eq!(enabled.next_run_at.unwrap().weekday(), chrono::Weekday::Sun);
    }

    // ── list_watches_for_sync ────────────────────────────────────────────

    #[tokio::test]
    async fn list_watches_for_sync_excludes_other_users_watches() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;

        let bs_watches = list_watches_for_sync(&pool, "ws-1", "user-b")
            .await
            .expect("list_watches_for_sync for user-b");

        assert_eq!(
            bs_watches.len(),
            1,
            "user-b should see exactly their own watch, not user-a's"
        );
        let seen_id = bs_watches[0]
            .get("watch_id")
            .and_then(|v| v.as_str())
            .expect("watch_id field");
        assert_eq!(seen_id, wb.watch_id, "should be user-b's watch");
        assert_ne!(seen_id, wa.watch_id, "must not leak user-a's watch");
    }

    /// KYO-480: `count_watches_for_sync` must apply the exact same
    /// `created_by` scoping as `list_watches_for_sync` — a count that leaked
    /// user-a's watch into user-b's total would make the client's own
    /// count-reconciliation check falsely detect (or worse, mask) a
    /// divergence, since it would be comparing against a wrong ground truth.
    #[tokio::test]
    async fn count_watches_for_sync_matches_list_scoping() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        create_test_watch(&pool, "user-a", "A's Watch").await;
        create_test_watch(&pool, "user-b", "B's First Watch").await;
        create_test_watch(&pool, "user-b", "B's Second Watch").await;

        let bs_count = count_watches_for_sync(&pool, "ws-1", "user-b")
            .await
            .expect("count_watches_for_sync for user-b");
        let bs_list = list_watches_for_sync(&pool, "ws-1", "user-b")
            .await
            .expect("list_watches_for_sync for user-b");

        assert_eq!(bs_count, 2, "user-b's count must include only their own two watches, not user-a's");
        assert_eq!(
            bs_count as usize,
            bs_list.len(),
            "count and list must agree — they are the same visibility scope over the same rows"
        );
    }

    // ── list_watches / search_watches (KYO-178) ──────────────────────────
    //
    // `list_watches` and `search_watches` previously filtered on
    // `workspace_id` alone, so any workspace member could read every other
    // member's private watches. These tests lock in `created_by = user_id`
    // scoping on both functions.

    #[tokio::test]
    async fn list_watches_excludes_other_users_watches() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;

        let bs_watches = list_watches(&pool, "ws-1", "user-b")
            .await
            .expect("list_watches for user-b");

        assert_eq!(
            bs_watches.len(),
            1,
            "user-b should see exactly their own watch, not user-a's"
        );
        assert_eq!(bs_watches[0].watch_id, wb.watch_id, "should be user-b's watch");
        assert_ne!(bs_watches[0].watch_id, wa.watch_id, "must not leak user-a's watch");
    }

    #[tokio::test]
    async fn search_watches_excludes_other_users_watches_with_query() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        // Both users have identically named watches matching the search term,
        // exercising the `has_query` branch (ILIKE on name/prompt) — this is what proves the renumbered
        // $3=user_id / $4=query bind chain is correct, since a bind-order
        // mistake would either error or silently leak user-a's row into
        // user-b's results.
        let wa = create_test_watch(&pool, "user-a", "Revenue Alert Watch").await;
        let wb = create_test_watch(&pool, "user-b", "Revenue Alert Watch").await;

        let results = search_watches(&pool, "ws-1", "user-b", Some("revenue"), 50)
            .await
            .expect("search_watches with query for user-b");

        assert_eq!(
            results.len(),
            1,
            "user-b should only match their own watch, not user-a's identically-named one"
        );
        assert_eq!(results[0].watch_id, wb.watch_id, "should be user-b's watch");
        assert_ne!(results[0].watch_id, wa.watch_id, "must not leak user-a's watch");
    }

    #[tokio::test]
    async fn search_watches_excludes_other_users_watches_without_query() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        // No query term — exercises the no-query branch.
        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;

        let results = search_watches(&pool, "ws-1", "user-b", None, 50)
            .await
            .expect("search_watches without query for user-b");

        assert_eq!(
            results.len(),
            1,
            "user-b should only see their own watch when listing without a query"
        );
        assert_eq!(results[0].watch_id, wb.watch_id, "should be user-b's watch");
        assert_ne!(results[0].watch_id, wa.watch_id, "must not leak user-a's watch");
    }

    // ── sync_log delta filtering ─────────────────────────────────────────

    #[tokio::test]
    async fn sync_delta_excludes_other_users_watch_creation() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        // B's cursor starts at the current watermark (0 — nothing synced yet).
        let cursor = sync_log_service::get_latest_sync_id(&pool, "ws-1")
            .await
            .expect("get_latest_sync_id");

        // A creates a watch — writes a private sync_log entry owned by A.
        let wa = create_test_watch(&pool, "user-a", "A's New Watch").await;

        let entries_for_b = sync_log_service::get_entries_since(&pool, "ws-1", cursor, "user-b", 100)
            .await
            .expect("get_entries_since for user-b");
        assert!(
            entries_for_b
                .iter()
                .all(|e| e.entity_id != wa.watch_id),
            "user-b's delta must not include user-a's private watch creation"
        );

        // B creates their own watch — B's delta must include it.
        let wb = create_test_watch(&pool, "user-b", "B's New Watch").await;
        let entries_for_b_after = sync_log_service::get_entries_since(&pool, "ws-1", cursor, "user-b", 100)
            .await
            .expect("get_entries_since for user-b after own create");
        assert!(
            entries_for_b_after
                .iter()
                .any(|e| e.entity_id == wb.watch_id),
            "user-b's delta must include their own watch creation"
        );
        assert!(
            entries_for_b_after
                .iter()
                .all(|e| e.entity_id != wa.watch_id),
            "user-b's delta still must not include user-a's watch after B creates their own"
        );
    }

    // ── Alerts queries ───────────────────────────────────────────────────

    #[tokio::test]
    async fn alerts_queries_exclude_other_users_alerts() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Alert Watch").await;
        insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        insert_triggered_alert(&pool, &wb.watch_id, "user-b").await;

        let count_for_b = get_unread_alerts_count(&pool, "ws-1", "user-b")
            .await
            .expect("get_unread_alerts_count for user-b");
        assert_eq!(
            count_for_b, 1,
            "user-b should only see their own watch's alert, not user-a's"
        );

        let (executions, total) =
            get_alerts_history(&pool, "ws-1", None, 50, 0, false, "user-b")
                .await
                .expect("get_alerts_history for user-b");
        assert_eq!(total, 1, "total should reflect only user-b's alert");
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].watch_id.as_deref(),
            Some(wb.watch_id.as_str()),
            "the returned alert must belong to user-b's watch"
        );
    }

    /// Regression test for the watch_id-join bug: `watch_executions.watch_id`
    /// is `ON DELETE SET NULL`, so once the parent watch is deleted, a join
    /// back to `watches` for ownership silently drops the alert — even for
    /// the watch's own creator. Ownership must be filtered via the
    /// denormalized `watch_executions.created_by` column instead, which
    /// survives watch deletion the same way `watch_name`/`workspace_id` do.
    #[tokio::test]
    async fn alerts_remain_visible_to_owner_after_watch_deleted() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch To Delete").await;
        insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        // Sanity check: alert is visible before deletion.
        let count_before = get_unread_alerts_count(&pool, "ws-1", "user-a")
            .await
            .expect("get_unread_alerts_count before delete");
        assert_eq!(count_before, 1, "alert should be visible before watch deletion");

        // Delete the parent watch — this sets watch_executions.watch_id to NULL
        // via the ON DELETE SET NULL foreign key.
        delete_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("delete_watch");

        let count_after = get_unread_alerts_count(&pool, "ws-1", "user-a")
            .await
            .expect("get_unread_alerts_count after delete");
        assert_eq!(
            count_after, 1,
            "alert must still be visible to its creator after the parent watch is deleted"
        );

        let (executions, total) =
            get_alerts_history(&pool, "ws-1", None, 50, 0, false, "user-a")
                .await
                .expect("get_alerts_history after delete");
        assert_eq!(
            total, 1,
            "alerts history must still include the alert after watch deletion"
        );
        assert_eq!(executions.len(), 1);
        assert_eq!(
            executions[0].watch_id, None,
            "watch_id should now be NULL (ON DELETE SET NULL)"
        );
        assert_eq!(
            executions[0].created_by.as_deref(),
            Some("user-a"),
            "created_by snapshot must survive watch deletion"
        );
    }

    /// A link's alert is found however far down the list it is, under the
    /// list's own access rules (KYO-1058).
    #[tokio::test]
    async fn an_alert_position_matches_the_list_and_its_access_rules() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "A's Watch").await;
        // All in the same second, so the order rests on the id as well.
        let mut ids = Vec::new();
        for _ in 0..25 {
            ids.push(insert_triggered_alert(&pool, &watch.watch_id, "user-a").await);
        }
        let other = create_test_watch(&pool, "user-b", "B's Watch").await;
        let others_alert = insert_triggered_alert(&pool, &other.watch_id, "user-b").await;
        let position = async |id: i32| {
            get_alert_position(&pool, id, "ws-1", "user-a")
                .await
                .expect("get_alert_position")
        };

        let oldest = ids[0];
        let at = position(oldest).await.expect("the oldest alert exists");
        assert_eq!(at, 24);
        let (listed, _) = get_alerts_history(&pool, "ws-1", None, 1, at, false, "user-a")
            .await
            .expect("get_alerts_history");
        assert_eq!(listed[0].id, oldest);

        delete_alert(&pool, ids[24], "ws-1", "user-a")
            .await
            .expect("delete_alert");
        assert_eq!(position(ids[24]).await, None, "a deleted alert");
        assert_eq!(position(oldest).await, Some(23), "deleted alerts are not listed");
        assert_eq!(position(others_alert).await, None, "another person's alert");
        assert_eq!(position(i32::MAX).await, None, "no such alert");
        assert_eq!(
            get_alert_position(&pool, oldest, "ws-2", "user-a")
                .await
                .expect("get_alert_position"),
            None,
            "another workspace"
        );
    }

    // ── Live broadcast routing ───────────────────────────────────────────

    #[tokio::test]
    async fn broadcast_watch_sync_routes_to_owner_only() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Broadcast Watch").await;

        let manager = crate::websocket::WebSocketManager::new(None, pool.clone());
        let (_conn_a, mut rx_a) = manager.connect("user-a").expect("connect user-a");
        let (_conn_b, mut rx_b) = manager.connect("user-b").expect("connect user-b");

        // Drain the immediate heartbeat each connect() sends.
        let heartbeat_a = rx_a.try_recv().expect("heartbeat for user-a");
        assert!(heartbeat_a.contains("heartbeat"));
        let heartbeat_b = rx_b.try_recv().expect("heartbeat for user-b");
        assert!(heartbeat_b.contains("heartbeat"));

        crate::websocket::helpers::broadcast_watch_sync(
            &pool,
            &manager,
            &wa.watch_id,
            "ws-1",
            SyncActionType::Insert,
            "user-a",
        )
        .await;

        let msg_a = rx_a
            .try_recv()
            .expect("owner (user-a) should receive the sync_action broadcast");
        assert!(msg_a.contains("sync_action"), "message should be a SyncAction: {msg_a}");
        assert!(msg_a.contains(&wa.watch_id), "message should reference the watch: {msg_a}");

        let result_b = rx_b.try_recv();
        assert!(
            result_b.is_err(),
            "non-owner (user-b) must NOT receive the watch broadcast, got: {result_b:?}"
        );
    }

    /// KYO-218 regression guard: an Upsert broadcast for a watch that exists
    /// must carry the full payload — `data` must be `Some` and the nested
    /// snapshot must round-trip back to the watch that was fetched.
    #[tokio::test]
    async fn broadcast_watch_sync_upsert_includes_full_payload() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Payload Watch").await;

        let manager = crate::websocket::WebSocketManager::new(None, pool.clone());
        let (_conn_a, mut rx_a) = manager.connect("user-a").expect("connect user-a");
        rx_a.try_recv().expect("heartbeat for user-a");

        crate::websocket::helpers::broadcast_watch_sync(
            &pool,
            &manager,
            &wa.watch_id,
            "ws-1",
            SyncActionType::Insert,
            "user-a",
        )
        .await;

        let msg_a = rx_a
            .try_recv()
            .expect("owner (user-a) should receive the sync_action broadcast");
        let envelope: serde_json::Value =
            serde_json::from_str(&msg_a).expect("broadcast message should be valid JSON");
        let sync_action = envelope
            .get("data")
            .expect("message envelope should carry a `data` field");
        assert_eq!(
            sync_action.get("action").and_then(|v| v.as_str()),
            Some("insert"),
            "sync action should be an insert: {sync_action}"
        );

        let payload = sync_action
            .get("data")
            .expect("sync action should carry a `data` field");
        assert!(
            !payload.is_null(),
            "Upsert broadcast for an existing watch must not have a null payload: {sync_action}"
        );

        let round_tripped: kyomi_core::models::Watch = serde_json::from_value(payload.clone())
            .expect("payload should deserialize back into a Watch");
        assert_eq!(round_tripped.watch_id, wa.watch_id);
        assert_eq!(round_tripped.name, wa.name);
    }

    /// KYO-218 regression guard: an Upsert broadcast for a watch that does
    /// NOT exist (deleted between the mutation and the broadcast, or a bad
    /// ID) must send no message at all rather than an Upsert with `data:
    /// None` — a payload-less Upsert is wire-indistinguishable from a
    /// Delete.
    #[tokio::test]
    async fn broadcast_watch_sync_upsert_for_missing_watch_sends_nothing() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let manager = crate::websocket::WebSocketManager::new(None, pool.clone());
        let (_conn_a, mut rx_a) = manager.connect("user-a").expect("connect user-a");
        rx_a.try_recv().expect("heartbeat for user-a");

        crate::websocket::helpers::broadcast_watch_sync(
            &pool,
            &manager,
            "watch-does-not-exist",
            "ws-1",
            SyncActionType::Insert,
            "user-a",
        )
        .await;

        let result_a = rx_a.try_recv();
        assert!(
            result_a.is_err(),
            "no message should be sent for an Upsert of a nonexistent watch, got: {result_a:?}"
        );
    }

    /// Regression guard for the fix itself: a Delete broadcast must still
    /// carry `data: None`. The fix must only suppress the broadcast for
    /// non-Delete actions when the fetch/serialize fails — it must not
    /// touch the Delete branch.
    #[tokio::test]
    async fn broadcast_watch_sync_delete_still_sends_null_payload() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch To Delete Broadcast").await;

        let manager = crate::websocket::WebSocketManager::new(None, pool.clone());
        let (_conn_a, mut rx_a) = manager.connect("user-a").expect("connect user-a");
        rx_a.try_recv().expect("heartbeat for user-a");

        crate::websocket::helpers::broadcast_watch_sync(
            &pool,
            &manager,
            &wa.watch_id,
            "ws-1",
            SyncActionType::Delete,
            "user-a",
        )
        .await;

        let msg_a = rx_a
            .try_recv()
            .expect("owner (user-a) should receive the Delete sync_action broadcast");
        let envelope: serde_json::Value =
            serde_json::from_str(&msg_a).expect("broadcast message should be valid JSON");
        let sync_action = envelope
            .get("data")
            .expect("message envelope should carry a `data` field");
        assert_eq!(
            sync_action.get("action").and_then(|v| v.as_str()),
            Some("delete"),
            "sync action should be a delete: {sync_action}"
        );
        assert_eq!(
            sync_action.get("data"),
            Some(&serde_json::Value::Null),
            "Delete broadcasts must still carry data: None: {sync_action}"
        );
    }

    #[tokio::test]
    async fn a_workspace_can_have_more_than_fifty_watches() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        for i in 0..51 {
            create_test_watch(&pool, "user-a", &format!("Watch {i}")).await;
        }
    }

    /// KYO-218: `create_watch`'s `write_sync_entry` call must produce a
    /// `sync_log` row with a non-null `data` payload when the watch
    /// serializes without error — locking in the persisted-log half of the
    /// fix (the live-broadcast half is covered by the tests above).
    #[tokio::test]
    async fn create_watch_sync_log_entry_has_non_null_data() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Sync Log Watch").await;

        let entries = sync_log_service::get_entries_since(&pool, "ws-1", 0, "user-a", 50)
            .await
            .expect("get_entries_since");

        let entry = entries
            .iter()
            .find(|e| e.entity_id == wa.watch_id)
            .expect("sync_log should contain an entry for the created watch");

        assert!(
            entry.data.is_some(),
            "sync_log row for a watch that serialized successfully must have non-null data: {entry:?}"
        );
    }

    // ── IDOR guards on single-record watch operations (KYO-179) ─────────
    //
    // Watches are strictly private to their creator. These tests cover
    // get_watch / update_watch / delete_watch / toggle_watch /
    // get_executions being scoped on ownership, not just workspace_id, and
    // confirm owner behaviour is completely unaffected.

    #[tokio::test]
    async fn get_watch_returns_none_for_non_owner() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Private Watch").await;

        let result = get_watch(&pool, &wa.watch_id, "ws-1", "user-b")
            .await
            .expect("get_watch should not error for a non-owner");
        assert!(
            result.is_none(),
            "user-b must not be able to fetch user-a's watch by ID"
        );
    }

    #[tokio::test]
    async fn update_watch_rejects_non_owner_and_leaves_watch_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;

        let attempted_update = WatchUpdate {
            name: Some("Hijacked Name".to_string()),
            prompt: Some("Hijacked prompt with enough characters".to_string()),
            ..Default::default()
        };

        let result = update_watch(&pool, &wa.watch_id, "ws-1", "user-b", &attempted_update).await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b's update of user-a's watch must fail with NotFound, got: {result:?}"
        );

        // Re-fetch as the owner — every field must be unchanged and the
        // watch must still exist.
        let refetched = get_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("get_watch as owner")
            .expect("watch must still exist");
        assert_eq!(refetched.name, wa.name, "name must be unchanged");
        assert_eq!(refetched.prompt, wa.prompt, "prompt must be unchanged");
    }

    #[tokio::test]
    async fn delete_watch_rejects_non_owner_and_leaves_watch_intact() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch To Keep").await;

        let result = delete_watch(&pool, &wa.watch_id, "ws-1", "user-b").await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b's delete of user-a's watch must fail with NotFound, got: {result:?}"
        );

        let still_exists = get_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("get_watch as owner")
            .is_some();
        assert!(
            still_exists,
            "watch must still exist after a non-owner's delete attempt"
        );
    }

    #[tokio::test]
    async fn toggle_watch_rejects_non_owner_and_leaves_enabled_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Toggle Watch").await;
        assert!(wa.enabled, "sanity check: watches are created enabled");

        let result = toggle_watch(&pool, &wa.watch_id, "ws-1", "user-b", false).await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b's toggle of user-a's watch must fail with NotFound, got: {result:?}"
        );

        let refetched = get_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("get_watch as owner")
            .expect("watch must still exist");
        assert!(
            refetched.enabled,
            "enabled state must be unchanged by a non-owner's toggle attempt"
        );
    }

    #[tokio::test]
    async fn get_executions_returns_empty_for_non_owner() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Execution Watch").await;
        insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        let executions = get_executions(&pool, &wa.watch_id, "ws-1", "user-b", 20)
            .await
            .expect("get_executions should not error for a non-owner");
        assert!(
            executions.is_empty(),
            "user-b must not see execution history for user-a's watch"
        );
    }

    #[tokio::test]
    async fn owner_can_still_get_update_toggle_and_delete_their_own_watch() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Own Watch").await;

        // get_watch as owner succeeds.
        let fetched = get_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("get_watch as owner")
            .expect("owner must be able to fetch their own watch");
        assert_eq!(fetched.watch_id, wa.watch_id);

        // update_watch as owner actually changes the field.
        let update = WatchUpdate {
            name: Some("A's Renamed Watch".to_string()),
            ..Default::default()
        };
        let updated = update_watch(&pool, &wa.watch_id, "ws-1", "user-a", &update)
            .await
            .expect("owner's update_watch must succeed");
        assert_eq!(updated.name, "A's Renamed Watch", "owner's update must take effect");

        // toggle_watch as owner succeeds and flips enabled.
        let toggled = toggle_watch(&pool, &wa.watch_id, "ws-1", "user-a", false)
            .await
            .expect("owner's toggle_watch must succeed");
        assert!(!toggled.enabled, "owner's toggle must take effect");

        // delete_watch as owner succeeds.
        let deleted_owner = delete_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("owner's delete_watch must succeed");
        assert_eq!(deleted_owner, "user-a");

        let gone = get_watch(&pool, &wa.watch_id, "ws-1", "user-a")
            .await
            .expect("get_watch after delete");
        assert!(gone.is_none(), "watch must be gone after owner deletes it");
    }

    // ── create_chat_session_from_alert (KYO-179 review gap) ─────────────
    //
    // `get_execution_by_id_only` is the primary, un-gated-until-now data
    // source for `continue_alert_in_chat` — the fallback `get_watch` call
    // was fixed in the first pass, but this path (reachable with nothing
    // but a guessed sequential `execution_id`) was not. These tests cover
    // the fix directly, including that no durable side effect (a chat
    // session owned by the attacker) is created on rejection.

    /// Insert a triggered alert execution carrying identifiable content in
    /// `agent_response` and `execution_trace` (watch_prompt/alert_title), so
    /// leak-detection assertions have something concrete to check for.
    /// Returns the new execution's `id`.
    async fn insert_triggered_alert_with_content(
        pool: &DbPool,
        watch_id: &str,
        created_by: &str,
        agent_response: &str,
        watch_prompt: &str,
        alert_title: &str,
    ) -> i32 {
        let sq = match pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        };
        let execution_trace = serde_json::json!({
            "watch_prompt": watch_prompt,
            "alert_title": alert_title,
        });
        let row: (i32,) = sqlx::query_as(
            "INSERT INTO watch_executions \
             (watch_id, workspace_id, status, alert_triggered, started_at, completed_at, \
              created_by, agent_response, execution_trace) \
             VALUES ($1, 'ws-1', 'success', 1, datetime('now'), datetime('now'), $2, $3, $4) \
             RETURNING id",
        )
        .bind(watch_id)
        .bind(created_by)
        .bind(agent_response)
        .bind(execution_trace.to_string())
        .fetch_one(sq)
        .await
        .expect("insert triggered alert with content");
        row.0
    }

    #[tokio::test]
    async fn create_chat_session_from_alert_rejects_non_owner_and_leaks_nothing() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Secret Revenue Watch").await;
        let execution_id = insert_triggered_alert_with_content(
            &pool,
            &wa.watch_id,
            "user-a",
            "SECRET: APAC revenue dropped 42 percent",
            "Check if revenue drops more than 10 percent in APAC",
            "Revenue Alert",
        )
        .await;

        let encryption_key = &[0u8; 32];

        // user-b guesses user-a's execution_id (a sequential integer).
        let result =
            create_chat_session_from_alert(&pool, encryption_key, "user-b", "ws-1", execution_id)
                .await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b must not be able to continue user-a's alert in chat, got: {result:?}"
        );

        let sq = match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        };

        // No chat session must exist for user-b as a side effect of the
        // rejected attempt — the leak this test guards against is durable
        // persistence into an attacker-owned session, not just the return
        // value.
        let session_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM chat_sessions WHERE user_id = 'user-b'")
                .fetch_one(sq)
                .await
                .expect("count chat_sessions for user-b");
        assert_eq!(
            session_count.0, 0,
            "a rejected alert-to-chat attempt must not create any chat session for the attacker"
        );

        // No message content must have been persisted anywhere user-b's
        // sessions could read it back from.
        let leaked_messages: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM chat_messages cm \
             JOIN chat_sessions cs ON cm.session_id = cs.session_id \
             WHERE cs.user_id = 'user-b'",
        )
        .fetch_one(sq)
        .await
        .expect("count chat_messages for user-b's sessions");
        assert_eq!(
            leaked_messages.0, 0,
            "no message content must have been persisted into any session owned by user-b"
        );
    }

    #[tokio::test]
    async fn create_chat_session_from_alert_succeeds_for_owner() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Own Alert Watch").await;
        let execution_id = insert_triggered_alert_with_content(
            &pool,
            &wa.watch_id,
            "user-a",
            "Revenue is stable this week",
            "Check if revenue drops more than 10 percent",
            "Revenue Alert",
        )
        .await;

        let encryption_key = &[0u8; 32];

        let session_id =
            create_chat_session_from_alert(&pool, encryption_key, "user-a", "ws-1", execution_id)
                .await
                .expect("owner's continue-alert-in-chat must succeed");

        let session = chat_service::get_session(&pool, &session_id)
            .await
            .expect("get_session")
            .expect("session must exist");
        assert_eq!(session.user_id, "user-a", "session must be owned by the caller");
        assert!(
            session.title.as_deref().unwrap_or_default().contains("Revenue Alert"),
            "session title must reflect the alert, got: {:?}",
            session.title
        );

        let messages = chat_service::get_session_messages(&pool, encryption_key, &session_id, 10)
            .await
            .expect("get_session_messages");
        assert!(
            messages
                .iter()
                .any(|m| m.content.contains("Revenue is stable this week")),
            "owner's session must contain the alert's agent_response"
        );
    }

    // ── Thinking trace of an execution (KYO-976) ────────────────────────

    const LONG_REASONING: &str = "Full untruncated reasoning that is far longer than the display limit.";

    /// Add an assistant message with one reasoning event (full text stored)
    /// and a completion event to `session_id`. Returns `(message_id, event_id)`.
    async fn add_traced_assistant_message(
        pool: &DbPool,
        session_id: &str,
        event_id: &str,
        full_text: &str,
    ) -> (String, String) {
        let key = &[0u8; 32];
        let event_id = event_id.to_string();
        let events = serde_json::json!([
            {"event_id": event_id, "event_type": "agent_thought", "title": "Planning",
             "description": "Full untruncated…", "has_full_text": true},
            {"event_id": "evt-done", "event_type": "agent_completed", "title": "Done"},
        ]);
        let metadata = serde_json::json!({ "thinking_events": events });
        let message_id = chat_service::add_message(
            pool, key, session_id, "assistant", "all clear", Some(&metadata), None, None, None,
            None, None, None, None, chat_service::MessageStatus::Complete,
        )
        .await
        .expect("add assistant message");
        let texts = std::collections::HashMap::from([(event_id.clone(), full_text.to_string())]);
        chat_service::store_thinking_event_details(pool, key, &message_id, &texts)
            .await
            .expect("store full text");
        (message_id, event_id)
    }

    /// A finished watch execution whose session holds one traced assistant
    /// message. Returns `(execution_id, session_id, message_id, event_id)`.
    async fn seed_execution_with_trace(
        pool: &DbPool,
        watch_id: &str,
    ) -> (i32, String, String, String) {
        let session_id = uuid::Uuid::new_v4().to_string();
        chat_service::create_session_with_id(
            pool, "user-a", "ws-1", &session_id, Some("Watch: t"), "watch_execution", None,
        )
        .await
        .expect("create execution session");
        let (message_id, event_id) =
            add_traced_assistant_message(pool, &session_id, "evt-reasoning-1", LONG_REASONING).await;

        let execution_id =
            insert_triggered_alert_with_content(pool, watch_id, "user-a", "all clear", "p", "t")
                .await;
        let sq = sqlite_pool(pool);
        sqlx::query("UPDATE watch_executions SET session_id = $1 WHERE id = $2")
            .bind(&session_id)
            .bind(execution_id)
            .execute(sq)
            .await
            .expect("link session to execution");
        (execution_id, session_id, message_id, event_id)
    }

    /// Test 3: the log viewer's source returns the assistant message id with
    /// the non-empty events.
    #[tokio::test]
    async fn execution_thinking_events_carry_the_assistant_message_id() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Trace Watch").await;
        let (execution_id, _, message_id, _) = seed_execution_with_trace(&pool, &watch.watch_id).await;

        let execution = get_execution_by_id(&pool, &watch.watch_id, execution_id, "ws-1", "user-a")
            .await
            .expect("load execution")
            .expect("execution exists");
        let trace = get_execution_thinking_events(&pool, &[0u8; 32], &execution)
            .await
            .expect("load thinking events");

        assert_eq!(trace.message_id.as_deref(), Some(message_id.as_str()));
        assert_eq!(trace.events.len(), 2, "{:?}", trace.events);
    }

    /// Test 4: "Continue in Chat" yields an assistant message whose events and
    /// full texts both resolve for the new message id.
    #[tokio::test]
    async fn continue_in_chat_keeps_thinking_events_and_full_text() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Trace Watch").await;
        let (execution_id, _, source_message_id, event_id) =
            seed_execution_with_trace(&pool, &watch.watch_id).await;
        let key = &[0u8; 32];

        let new_session =
            create_chat_session_from_alert(&pool, key, "user-a", "ws-1", execution_id)
                .await
                .expect("continue in chat");

        let trace = load_session_thinking_trace(&pool, key, &new_session)
            .await
            .expect("load new session trace")
            .expect("new session has a trace");
        assert_ne!(trace.message_id.as_deref(), Some(source_message_id.as_str()), "a new assistant message");
        assert_eq!(trace.events.len(), 2);

        let full = chat_service::get_thinking_event_detail(
            &pool, key, trace.message_id.as_deref().expect("message id"), &event_id, "user-a", "ws-1",
        )
        .await
        .expect("detail lookup")
        .expect("full text resolves for the new message id");
        assert_eq!(full, LONG_REASONING);
    }

    /// With two traced assistant messages in one session (a validation retry),
    /// the existing selection rule applies: the first one, with its own events
    /// and full texts. The retry's steps stay in the database.
    #[tokio::test]
    async fn execution_trace_uses_the_first_traced_assistant_message() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Retry Watch").await;
        let (execution_id, session_id, first_message_id, first_event_id) =
            seed_execution_with_trace(&pool, &watch.watch_id).await;
        let (retry_message_id, _) =
            add_traced_assistant_message(&pool, &session_id, "evt-retry-1", "retry reasoning").await;
        assert_ne!(first_message_id, retry_message_id);

        let execution = get_execution_by_id(&pool, &watch.watch_id, execution_id, "ws-1", "user-a")
            .await
            .expect("load execution")
            .expect("execution exists");
        let key = &[0u8; 32];
        let trace = get_execution_thinking_events(&pool, key, &execution)
            .await
            .expect("load thinking events");

        assert_eq!(trace.message_id.as_deref(), Some(first_message_id.as_str()));
        let full = chat_service::get_thinking_event_detail(
            &pool, key, &first_message_id, &first_event_id, "user-a", "ws-1",
        )
        .await
        .expect("detail lookup");
        assert_eq!(full.as_deref(), Some(LONG_REASONING));
    }

    /// An old alert with no trace data at all still continues in chat: empty is
    /// not an error.
    #[tokio::test]
    async fn continue_in_chat_works_for_an_alert_with_no_trace() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Old Watch").await;
        let execution_id = insert_triggered_alert_with_content(
            &pool, &watch.watch_id, "user-a", "old answer", "old prompt", "Old Alert",
        )
        .await;
        let key = &[0u8; 32];

        let session = create_chat_session_from_alert(&pool, key, "user-a", "ws-1", execution_id)
            .await
            .expect("an alert without a trace continues in chat");

        let trace = load_session_thinking_trace(&pool, key, &session)
            .await
            .expect("load new session trace");
        assert!(trace.is_none(), "there is no trace to carry over");
        let messages = chat_service::get_session_messages(&pool, key, &session, 10)
            .await
            .expect("messages");
        assert!(messages.iter().any(|m| m.content.contains("old answer")));
    }

    /// An old execution that stored its events on `execution_trace` (the
    /// fallback this ticket leaves as is) keeps them in the continued chat;
    /// there are no full texts to copy.
    #[tokio::test]
    async fn continue_in_chat_keeps_the_execution_trace_events_fallback() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Old Watch").await;
        let execution_id = insert_triggered_alert_with_content(
            &pool, &watch.watch_id, "user-a", "old answer", "old prompt", "Old Alert",
        )
        .await;
        let trace = serde_json::json!({
            "watch_prompt": "old prompt",
            "alert_title": "Old Alert",
            "events": [{"event_id": "old-1", "event_type": "agent_thought", "title": "Planning"}],
        });
        sqlx::query("UPDATE watch_executions SET execution_trace = $1 WHERE id = $2")
            .bind(trace.to_string())
            .bind(execution_id)
            .execute(sqlite_pool(&pool))
            .await
            .expect("store legacy events");
        let key = &[0u8; 32];

        let session = create_chat_session_from_alert(&pool, key, "user-a", "ws-1", execution_id)
            .await
            .expect("continue in chat");

        let carried = load_session_thinking_trace(&pool, key, &session)
            .await
            .expect("load new session trace")
            .expect("the legacy events are carried over");
        assert_eq!(carried.events.len(), 1);
    }

    /// If copying a detail row fails, no assistant message is left behind in
    /// the continued chat: message and details are created together or not at
    /// all. The failure is injected with a trigger on the details table.
    #[tokio::test]
    async fn continue_in_chat_leaves_no_message_when_the_detail_copy_fails() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Trace Watch").await;
        let (execution_id, _, source_message_id, _) =
            seed_execution_with_trace(&pool, &watch.watch_id).await;
        let sq = sqlite_pool(&pool);
        sqlx::query(
            "CREATE TRIGGER fail_detail_copy BEFORE INSERT ON thinking_event_details \
             BEGIN SELECT RAISE(ABORT, 'injected copy failure'); END",
        )
        .execute(sq)
        .await
        .expect("install failure trigger");

        let result =
            create_chat_session_from_alert(&pool, &[0u8; 32], "user-a", "ws-1", execution_id).await;
        assert!(result.is_err(), "the failed copy must fail the call: {result:?}");

        let stray: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM chat_messages WHERE role = 'assistant' AND message_id != $1",
        )
        .bind(&source_message_id)
        .fetch_one(sq)
        .await
        .expect("count assistant messages");
        assert_eq!(stray.0, 0, "no assistant message may survive a failed detail copy");
    }

    /// An old execution whose `execution_trace.events` is an empty array keeps
    /// the exact main behaviour: the new message is saved with an empty
    /// `thinking_events` list.
    #[tokio::test]
    async fn continue_in_chat_keeps_an_empty_legacy_events_array() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;
        let watch = create_test_watch(&pool, "user-a", "Old Watch").await;
        let execution_id = insert_triggered_alert_with_content(
            &pool, &watch.watch_id, "user-a", "old answer", "old prompt", "Old Alert",
        )
        .await;
        let trace = serde_json::json!({
            "watch_prompt": "old prompt", "alert_title": "Old Alert", "events": [],
        });
        sqlx::query("UPDATE watch_executions SET execution_trace = $1 WHERE id = $2")
            .bind(trace.to_string())
            .bind(execution_id)
            .execute(sqlite_pool(&pool))
            .await
            .expect("store legacy events");
        let key = &[0u8; 32];

        let session = create_chat_session_from_alert(&pool, key, "user-a", "ws-1", execution_id)
            .await
            .expect("continue in chat");

        let messages = chat_service::get_session_messages(&pool, key, &session, 10)
            .await
            .expect("messages");
        let assistant = messages.iter().find(|m| m.message_type == "assistant").expect("assistant");
        assert_eq!(
            assistant.metadata.get("thinking_events"),
            Some(&serde_json::json!([])),
            "{:?}",
            assistant.metadata
        );
    }

    // ── Alert mutation IDOR guards (KYO-204) ─────────────────────────────
    //
    // `mark_alert_read`, `mark_alert_unread`, `delete_alert`, `restore_alert`,
    // `bulk_delete_alerts`, `bulk_mark_alerts_read`, and
    // `bulk_mark_alerts_unread` all previously scoped their `WHERE` clause on
    // `workspace_id` alone (any `user_id` bind was for an audit column only,
    // e.g. `deleted_by`), so any workspace member could mutate another
    // member's alerts by guessing a sequential `execution_id`. All seven now
    // filter on `watch_executions.created_by`, matching the read-path
    // precedent set by `get_alerts_history` / `get_execution_by_id_only`
    // (KYO-179). `bulk_delete_alerts` was not in the original ticket's gap
    // table — it was found to have the identical defect while auditing
    // `delete_alert`'s callers, and is covered here alongside the other six.
    //
    // Every non-owner test asserts both the call's own contract (error, or
    // `Ok` with zero/partial rows affected — per that function's existing
    // zero-rows behaviour) AND that the target row is genuinely unchanged,
    // re-read via the already-privacy-scoped `get_execution_by_id_only` as
    // the owner. A fix that mutates the row and then merely reports failure
    // would still pass a return-value-only assertion.

    #[tokio::test]
    async fn mark_alert_read_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        mark_alert_read(&pool, execution_id, "ws-1", "user-b")
            .await
            .expect("mark_alert_read must not error for a non-owner (silent no-op)");

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert!(
            refetched.read_at.is_none(),
            "user-b's mark_alert_read must not have marked user-a's alert as read"
        );
    }

    #[tokio::test]
    async fn mark_alert_unread_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        // Owner marks it read first so there's a read_at value to protect.
        mark_alert_read(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("owner's mark_alert_read must succeed");
        let read_at_before = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must exist")
            .read_at
            .expect("read_at must be set after owner marks read");

        mark_alert_unread(&pool, execution_id, "ws-1", "user-b")
            .await
            .expect("mark_alert_unread must not error for a non-owner (silent no-op)");

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert_eq!(
            refetched.read_at,
            Some(read_at_before),
            "user-b's mark_alert_unread must not have cleared user-a's read_at"
        );
    }

    #[tokio::test]
    async fn delete_alert_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        let result = delete_alert(&pool, execution_id, "ws-1", "user-b").await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b's delete of user-a's alert must fail with NotFound, got: {result:?}"
        );

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert!(
            refetched.deleted_at.is_none(),
            "alert must not be soft-deleted by a non-owner"
        );
        assert!(
            refetched.deleted_by.is_none(),
            "deleted_by must not be set by a non-owner"
        );
    }

    #[tokio::test]
    async fn restore_alert_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        // Owner deletes it first so there's a deleted state to protect.
        delete_alert(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("owner's delete_alert must succeed");
        let deleted_state = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must exist");
        let deleted_at_before = deleted_state
            .deleted_at
            .expect("deleted_at must be set after owner deletes");
        let deleted_by_before = deleted_state.deleted_by.clone();
        assert_eq!(deleted_by_before.as_deref(), Some("user-a"));

        let result = restore_alert(&pool, execution_id, "ws-1", "user-b").await;
        assert!(
            matches!(result, Err(kyomi_core::Error::NotFound(_))),
            "user-b's restore of user-a's alert must fail with NotFound, got: {result:?}"
        );

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert_eq!(
            refetched.deleted_at,
            Some(deleted_at_before),
            "deleted_at must be unchanged by a non-owner's restore attempt"
        );
        assert_eq!(
            refetched.deleted_by, deleted_by_before,
            "deleted_by must be unchanged by a non-owner's restore attempt"
        );
    }

    #[tokio::test]
    async fn bulk_delete_alerts_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        let count = bulk_delete_alerts(&pool, &[execution_id], "ws-1", "user-b")
            .await
            .expect("bulk_delete_alerts must not error for a non-owner batch");
        assert_eq!(
            count, 0,
            "bulk_delete_alerts must not affect any rows for a non-owned id"
        );

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert!(
            refetched.deleted_at.is_none(),
            "alert must not be soft-deleted by a non-owner's bulk delete"
        );
    }

    #[tokio::test]
    async fn bulk_mark_alerts_read_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        let count = bulk_mark_alerts_read(&pool, &[execution_id], "ws-1", "user-b")
            .await
            .expect("bulk_mark_alerts_read must not error for a non-owner batch");
        assert_eq!(
            count, 0,
            "bulk_mark_alerts_read must not affect any rows for a non-owned id"
        );

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert!(
            refetched.read_at.is_none(),
            "alert must not be marked read by a non-owner's bulk mark-read"
        );
    }

    #[tokio::test]
    async fn bulk_mark_alerts_unread_rejects_non_owner_and_leaves_alert_unchanged() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Alert Watch").await;
        let execution_id = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        mark_alert_read(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("owner's mark_alert_read must succeed");
        let read_at_before = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must exist")
            .read_at
            .expect("read_at must be set");

        let count = bulk_mark_alerts_unread(&pool, &[execution_id], "ws-1", "user-b")
            .await
            .expect("bulk_mark_alerts_unread must not error for a non-owner batch");
        assert_eq!(
            count, 0,
            "bulk_mark_alerts_unread must not affect any rows for a non-owned id"
        );

        let refetched = get_execution_by_id_only(&pool, execution_id, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only as owner")
            .expect("execution must still exist");
        assert_eq!(
            refetched.read_at,
            Some(read_at_before),
            "read_at must be unchanged by a non-owner's bulk mark-unread"
        );
    }

    #[tokio::test]
    async fn owner_can_still_mark_delete_restore_and_bulk_mutate_their_own_alerts() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Lifecycle Watch").await;

        // mark_alert_read / mark_alert_unread as owner.
        let exec1 = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        mark_alert_read(&pool, exec1, "ws-1", "user-a")
            .await
            .expect("owner's mark_alert_read must succeed");
        let after_read = get_execution_by_id_only(&pool, exec1, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only")
            .expect("execution must exist");
        assert!(
            after_read.read_at.is_some(),
            "owner's mark_alert_read must take effect"
        );

        mark_alert_unread(&pool, exec1, "ws-1", "user-a")
            .await
            .expect("owner's mark_alert_unread must succeed");
        let after_unread = get_execution_by_id_only(&pool, exec1, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only")
            .expect("execution must exist");
        assert!(
            after_unread.read_at.is_none(),
            "owner's mark_alert_unread must take effect"
        );

        // delete_alert / restore_alert as owner.
        let exec2 = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        delete_alert(&pool, exec2, "ws-1", "user-a")
            .await
            .expect("owner's delete_alert must succeed");
        let after_delete = get_execution_by_id_only(&pool, exec2, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only")
            .expect("execution must exist");
        assert!(
            after_delete.deleted_at.is_some(),
            "owner's delete_alert must take effect"
        );
        assert_eq!(after_delete.deleted_by.as_deref(), Some("user-a"));

        restore_alert(&pool, exec2, "ws-1", "user-a")
            .await
            .expect("owner's restore_alert must succeed");
        let after_restore = get_execution_by_id_only(&pool, exec2, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only")
            .expect("execution must exist");
        assert!(
            after_restore.deleted_at.is_none(),
            "owner's restore_alert must take effect"
        );
        assert!(after_restore.deleted_by.is_none());

        // Bulk ops as owner.
        let exec3 = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        let exec4 = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;

        let read_count = bulk_mark_alerts_read(&pool, &[exec3, exec4], "ws-1", "user-a")
            .await
            .expect("owner's bulk_mark_alerts_read must succeed");
        assert_eq!(
            read_count, 2,
            "owner's bulk_mark_alerts_read must affect both rows"
        );

        let unread_count = bulk_mark_alerts_unread(&pool, &[exec3, exec4], "ws-1", "user-a")
            .await
            .expect("owner's bulk_mark_alerts_unread must succeed");
        assert_eq!(
            unread_count, 2,
            "owner's bulk_mark_alerts_unread must affect both rows"
        );

        let delete_count = bulk_delete_alerts(&pool, &[exec3, exec4], "ws-1", "user-a")
            .await
            .expect("owner's bulk_delete_alerts must succeed");
        assert_eq!(
            delete_count, 2,
            "owner's bulk_delete_alerts must affect both rows"
        );
    }

    #[tokio::test]
    async fn bulk_delete_alerts_mixed_batch_affects_only_callers_own_alert() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;
        let exec_a = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        let exec_b = insert_triggered_alert(&pool, &wb.watch_id, "user-b").await;

        let count = bulk_delete_alerts(&pool, &[exec_a, exec_b], "ws-1", "user-b")
            .await
            .expect("bulk_delete_alerts for a mixed batch must not error");
        assert_eq!(
            count, 1,
            "mixed batch must only affect the caller's own alert"
        );

        let a_state = get_execution_by_id_only(&pool, exec_a, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only for A")
            .expect("A's execution must still exist");
        assert!(
            a_state.deleted_at.is_none(),
            "A's alert must be untouched by B's mixed-batch delete"
        );

        let b_state = get_execution_by_id_only(&pool, exec_b, "ws-1", "user-b")
            .await
            .expect("get_execution_by_id_only for B")
            .expect("B's execution must still exist");
        assert!(
            b_state.deleted_at.is_some(),
            "B's own alert must have been deleted"
        );
    }

    #[tokio::test]
    async fn bulk_mark_alerts_read_mixed_batch_affects_only_callers_own_alert() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;
        let exec_a = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        let exec_b = insert_triggered_alert(&pool, &wb.watch_id, "user-b").await;

        let count = bulk_mark_alerts_read(&pool, &[exec_a, exec_b], "ws-1", "user-b")
            .await
            .expect("bulk_mark_alerts_read for a mixed batch must not error");
        assert_eq!(
            count, 1,
            "mixed batch must only affect the caller's own alert"
        );

        let a_state = get_execution_by_id_only(&pool, exec_a, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only for A")
            .expect("A's execution must still exist");
        assert!(
            a_state.read_at.is_none(),
            "A's alert must be untouched by B's mixed-batch mark-read"
        );

        let b_state = get_execution_by_id_only(&pool, exec_b, "ws-1", "user-b")
            .await
            .expect("get_execution_by_id_only for B")
            .expect("B's execution must still exist");
        assert!(
            b_state.read_at.is_some(),
            "B's own alert must have been marked read"
        );
    }

    #[tokio::test]
    async fn bulk_mark_alerts_unread_mixed_batch_affects_only_callers_own_alert() {
        let pool = test_pool().await;
        seed_two_users_one_workspace(sqlite_pool(&pool), "a@test.local", "b@test.local").await;

        let wa = create_test_watch(&pool, "user-a", "A's Watch").await;
        let wb = create_test_watch(&pool, "user-b", "B's Watch").await;
        let exec_a = insert_triggered_alert(&pool, &wa.watch_id, "user-a").await;
        let exec_b = insert_triggered_alert(&pool, &wb.watch_id, "user-b").await;

        // Both start read so there's an unread transition to protect/apply.
        mark_alert_read(&pool, exec_a, "ws-1", "user-a")
            .await
            .expect("owner's mark_alert_read for A must succeed");
        mark_alert_read(&pool, exec_b, "ws-1", "user-b")
            .await
            .expect("owner's mark_alert_read for B must succeed");

        let count = bulk_mark_alerts_unread(&pool, &[exec_a, exec_b], "ws-1", "user-b")
            .await
            .expect("bulk_mark_alerts_unread for a mixed batch must not error");
        assert_eq!(
            count, 1,
            "mixed batch must only affect the caller's own alert"
        );

        let a_state = get_execution_by_id_only(&pool, exec_a, "ws-1", "user-a")
            .await
            .expect("get_execution_by_id_only for A")
            .expect("A's execution must still exist");
        assert!(
            a_state.read_at.is_some(),
            "A's alert must still be read — untouched by B's mixed-batch mark-unread"
        );

        let b_state = get_execution_by_id_only(&pool, exec_b, "ws-1", "user-b")
            .await
            .expect("get_execution_by_id_only for B")
            .expect("B's execution must still exist");
        assert!(
            b_state.read_at.is_none(),
            "B's own alert must have been marked unread"
        );
    }
}

#[cfg(test)]
mod weekday_repair_tests {
    use super::*;

    async fn assert_repair(db: &DbPool) {
        let old: DateTime<Utc> = "2026-10-03T09:00:00Z".parse().unwrap();
        let cutoff: DateTime<Utc> = "2026-10-03T00:00:00Z".parse().unwrap();
        for (id, schedule, enabled) in [
            ("a", "0 9 * * 7", true),
            ("b", "0 9 * * 1", true),
            ("c", "invalid disabled schedule", false),
        ] {
            kyomi_core::db_execute!(db,
                "INSERT INTO watches (watch_id, schedule, enabled, next_run_at, retry_pending) \
                 VALUES ($1, $2, $3, $4, $5)",
                id, schedule, enabled, old, true).unwrap();
        }
        assert_eq!(recalculate_watch_next_runs(db, cutoff).await.unwrap(), 3);
        assert_eq!(recalculate_watch_next_runs(db, cutoff).await.unwrap(), 0);
        #[derive(Debug, sqlx::FromRow)]
        struct Row {
            watch_id: String,
            schedule: String,
            enabled: bool,
            next_run_at: Option<DateTime<Utc>>,
            retry_pending: bool,
        }
        let rows = kyomi_core::db_fetch_all!(
            db,
            Row,
            "SELECT watch_id, schedule, enabled, next_run_at, retry_pending FROM watches ORDER BY watch_id"
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].watch_id, "a");
        assert_eq!(rows[0].schedule, "0 9 * * 7");
        assert!(rows[0].enabled);
        assert_eq!(
            rows[0].next_run_at,
            Some("2026-10-04T09:00:00Z".parse().unwrap())
        );
        assert_eq!(rows[1].schedule, "0 9 * * 1");
        assert_eq!(
            rows[1].next_run_at,
            Some("2026-10-05T09:00:00Z".parse().unwrap())
        );
        assert!(!rows[2].enabled);
        assert_eq!(rows[2].next_run_at, None);
        assert!(rows.iter().all(|row| !row.retry_pending), "repair clears a pending second try");

        // Ensure an invalid enabled schedule aborts and rolls back preceding writes.
        kyomi_core::db_execute!(
            db,
            "UPDATE watches SET next_run_at = $1 WHERE watch_id = 'a'",
            old
        )
        .unwrap();
        kyomi_core::db_execute!(
            db,
            "UPDATE watches SET enabled = $1 WHERE watch_id = 'c'",
            true
        )
        .unwrap();
        assert!(recalculate_watch_next_runs(db, cutoff).await.is_err());
        let row = kyomi_core::db_fetch_one!(
            db,
            Row,
            "SELECT watch_id, schedule, enabled, next_run_at, retry_pending FROM watches WHERE watch_id = 'a'"
        )
        .unwrap();
        assert_eq!(row.next_run_at, Some(old), "repair must be atomic");
    }

    #[tokio::test]
    async fn repair_sqlite_is_atomic_and_idempotent() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE watches (watch_id TEXT PRIMARY KEY, schedule TEXT NOT NULL, timezone TEXT, enabled BOOLEAN NOT NULL, next_run_at TEXT, retry_pending BOOLEAN NOT NULL DEFAULT 0)")
            .execute(&pool).await.unwrap();
        assert_repair(&DbPool::Sqlite(pool)).await;
    }

    #[tokio::test]
    async fn repair_postgres_is_atomic_and_idempotent() {
        let Some(db) =
            crate::test_pg::postgres_test_pool_or_skip("repair_postgres_is_atomic_and_idempotent")
                .await
        else {
            return;
        };
        // A dedicated single connection and temporary table isolate this repair
        // from every other test and its real watches table in the test database.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*db.pg_pool().connect_options()).clone())
            .await
            .unwrap();
        sqlx::query("CREATE TEMPORARY TABLE watches (watch_id TEXT PRIMARY KEY, schedule TEXT NOT NULL, timezone TEXT, enabled BOOLEAN NOT NULL, next_run_at TIMESTAMPTZ, retry_pending BOOLEAN NOT NULL DEFAULT false)")
            .execute(&pool).await.unwrap();
        assert_repair(&DbPool::Postgres(pool)).await;
    }
}

#[cfg(test)]
#[path = "watch_timezone_tests.rs"]
mod timezone_tests;

#[cfg(test)]
#[path = "watch_service/duplicate_names_tests.rs"]
mod duplicate_names_tests;

#[cfg(test)]
#[path = "watch_service/name_uniqueness_migration_tests.rs"]
mod name_uniqueness_migration_tests;
