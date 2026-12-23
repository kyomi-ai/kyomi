// SPDX-License-Identifier: AGPL-3.0-or-later

//! Telling the operator, by Slack and email, that someone is guessing
//! passwords or probing the server.
//!
//! Every replica evaluates the same database. One lease row lets only one of
//! them evaluate and send at a time, and each condition's last delivery per
//! channel limits it to one message per [`repeat_seconds`]. A replica that dies
//! while sending leaves its lease to expire; the next one sends what is still
//! due. The one cost of that is a duplicate when a replica dies after a
//! delivery and before recording it.
//!
//! [`repeat_seconds`]: kyomi_core::constants::SecurityAlertConstants::repeat_seconds

use std::collections::HashSet;
use std::time::Duration;

use kyomi_core::constants::SecurityAlertConstants;
use kyomi_core::{db_execute, db_fetch_all, db_fetch_scalar, sql_compat, DbPool};

use crate::email_service::EmailService;
use crate::notifications::{post_slack_webhook, AdminNoticeRoute};
use crate::security_events::{prune, RefusedTally};

const LEASE_NAME: &str = "evaluator";
/// Longer than both channels' send timeouts together, so a live sender keeps
/// its lease.
const LEASE_SECONDS: i64 = 180;
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const EVALUATE_EVERY: Duration = Duration::from_secs(30);
const FLUSH_EVERY: Duration = Duration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

const TOTAL_KEY: &str = "total";
const REFUSED_KEY: &str = "refused";

fn account_key(user_id: &str) -> String {
    format!("account:{user_id}")
}

/// Count, send and prune for as long as the server runs.
///
/// `shutdown` resolves when the server stops.
pub async fn run(
    db: DbPool,
    route: AdminNoticeRoute,
    email_service: EmailService,
    tally: std::sync::Arc<RefusedTally>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) {
    let holder = uuid::Uuid::new_v4().to_string();
    let mut flush = tokio::time::interval(FLUSH_EVERY);
    let mut evaluate_tick = tokio::time::interval(EVALUATE_EVERY);
    let mut prune_tick = tokio::time::interval(PRUNE_EVERY);
    let (stop, stopped) = tokio::sync::watch::channel(());
    let mut flush_stopped = stopped.clone();
    let mut alert_stopped = stopped;
    let stopping = async {
        shutdown.await;
        // Both receivers live until this function returns.
        let _ = stop.send(());
    };
    // Flushing runs beside sending, so a slow mail server cannot hold counts
    // back. It stops only between flushes: a flush holds counts that are
    // nowhere else until it has written them.
    let flushing = async {
        loop {
            tokio::select! {
                _ = flush.tick() => tally.flush(&db).await,
                _ = flush_stopped.changed() => break,
            }
        }
        tally.flush(&db).await;
    };
    let alerting = async {
        loop {
            tokio::select! {
                _ = evaluate_tick.tick() => {
                    if let Err(e) = evaluate(&db, &route, &email_service, &holder).await {
                        tracing::error!(error = %e, "Failed to evaluate security alerts");
                    }
                }
                _ = prune_tick.tick() => {
                    if let Err(e) = prune(&db).await {
                        tracing::error!(error = %e, "Failed to prune security records");
                    }
                }
            }
        }
    };
    // An unsent alert is retried by whichever replica takes the lease next, so
    // sending can be cut off.
    let alerting = async {
        tokio::select! {
            _ = alerting => {}
            _ = alert_stopped.changed() => {}
        }
    };
    tokio::join!(stopping, flushing, alerting);
}

/// A delivery route for alerts.
#[derive(Clone, Copy)]
enum Channel<'a> {
    Slack(&'a str),
    Email {
        service: &'a EmailService,
        to: &'a str,
    },
}

impl Channel<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Slack(_) => "slack",
            Self::Email { .. } => "email",
        }
    }

    async fn deliver(self, alert: &Alert) -> kyomi_core::Result<()> {
        let send = async {
            match self {
                Self::Slack(url) => post_slack_webhook(url, &alert.slack_payload()).await,
                Self::Email { service, to } => {
                    let rows = alert.rows();
                    let sections: Vec<(&str, &str)> = rows
                        .iter()
                        .map(|(label, value)| (label.as_str(), value.as_str()))
                        .collect();
                    service
                        .send_admin_notification(to, SUBJECT, &sections, None)
                        .await
                        .map_err(|e| kyomi_core::Error::Internal(e.to_string()))
                }
            }
        };
        tokio::time::timeout(SEND_TIMEOUT, send)
            .await
            .map_err(|_| kyomi_core::Error::Internal("sending timed out".into()))?
    }
}

/// Evaluate every condition and send what is due, unless another replica is
/// doing so. `holder` identifies this replica.
pub async fn evaluate(
    db: &DbPool,
    route: &AdminNoticeRoute,
    email_service: &EmailService,
    holder: &str,
) -> kyomi_core::Result<()> {
    let mut channels = Vec::new();
    if let Some(url) = route.slack_webhook_url() {
        channels.push(Channel::Slack(url));
    }
    if let Some(to) = route.email()
        && email_service.is_configured()
    {
        channels.push(Channel::Email {
            service: email_service,
            to,
        });
    }
    if channels.is_empty() || !take_lease(db, holder).await? {
        return Ok(());
    }

    let limits = &kyomi_core::constants::get().security_alerts;
    let state = Conditions::load(db, limits).await?;
    let mut all_delivered = true;
    for channel in channels {
        let due = state.due_for(db, limits, channel.name()).await?;
        if due.is_empty() {
            continue;
        }
        let alert = Alert::compose(db, limits, &due).await?;
        match channel.deliver(&alert).await {
            Ok(()) => {
                for key in due.keys() {
                    mark_sent(db, &key, channel.name()).await?;
                }
                tracing::warn!(channel = channel.name(), "Security alert sent");
            }
            Err(e) => {
                all_delivered = false;
                tracing::error!(channel = channel.name(), error = %e, "Failed to send security alert");
            }
        }
    }
    // After a failure the lease is left to expire, which paces the retry.
    if all_delivered {
        release_lease(db, holder).await?;
    }
    Ok(())
}

async fn take_lease(db: &DbPool, holder: &str) -> kyomi_core::Result<bool> {
    let now = sql_compat::epoch_now(db.is_postgres());
    let sql = format!(
        "INSERT INTO security_alert_lease (name, holder, expires_at) \
         VALUES ($1, $2, {now} + {LEASE_SECONDS}) \
         ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, expires_at = excluded.expires_at \
         WHERE security_alert_lease.expires_at <= {now}"
    );
    let result = db_execute!(db, sqlx::AssertSqlSafe(sql), LEASE_NAME, holder)?;
    Ok(result.rows_affected() == 1)
}

async fn release_lease(db: &DbPool, holder: &str) -> kyomi_core::Result<()> {
    db_execute!(
        db,
        "UPDATE security_alert_lease SET expires_at = 0 WHERE name = $1 AND holder = $2",
        LEASE_NAME,
        holder
    )?;
    Ok(())
}

async fn mark_sent(db: &DbPool, key: &str, channel: &str) -> kyomi_core::Result<()> {
    let now = sql_compat::epoch_now(db.is_postgres());
    let sql = format!(
        "INSERT INTO security_alerts_sent (alert_key, channel, sent_at) VALUES ($1, $2, {now}) \
         ON CONFLICT (alert_key, channel) DO UPDATE SET sent_at = excluded.sent_at"
    );
    db_execute!(db, sqlx::AssertSqlSafe(sql), key, channel)?;
    Ok(())
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct AccountCount {
    user_id: String,
    email: Option<String>,
    failures: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct AddressCount {
    ip_address: String,
    total: i64,
}

/// The conditions that hold right now.
struct Conditions {
    accounts: Vec<AccountCount>,
    total_failures: i64,
    refused: Vec<AddressCount>,
}

impl Conditions {
    async fn load(db: &DbPool, limits: &SecurityAlertConstants) -> kyomi_core::Result<Self> {
        let now = sql_compat::epoch_now(db.is_postgres());
        let window = limits.window_seconds;

        let sql = format!(
            "SELECT f.user_id, u.email, COUNT(*) AS failures \
             FROM auth_failures f LEFT JOIN users u ON u.user_id = f.user_id \
             WHERE f.occurred_at > {now} - {window} AND f.user_id IS NOT NULL \
             GROUP BY f.user_id, u.email \
             HAVING COUNT(*) >= {} \
             ORDER BY failures DESC, f.user_id",
            limits.account_failed_logins
        );
        let accounts = db_fetch_all!(db, AccountCount, sqlx::AssertSqlSafe(sql))?;

        let sql =
            format!("SELECT COUNT(*) FROM auth_failures WHERE occurred_at > {now} - {window}");
        let total_failures = db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql))?;

        let sql = format!(
            "SELECT ip_address, CAST(SUM(request_count) AS BIGINT) AS total \
             FROM refused_requests WHERE minute_start > {now} - {window} \
             GROUP BY ip_address HAVING SUM(request_count) >= {} \
             ORDER BY total DESC, ip_address",
            limits.refused_requests_per_address
        );
        let refused = db_fetch_all!(db, AddressCount, sqlx::AssertSqlSafe(sql))?;

        Ok(Self {
            accounts,
            total_failures,
            refused,
        })
    }

    /// The conditions not yet reported on `channel` in the repeat period.
    async fn due_for(
        &self,
        db: &DbPool,
        limits: &SecurityAlertConstants,
        channel: &str,
    ) -> kyomi_core::Result<Due> {
        let now = sql_compat::epoch_now(db.is_postgres());
        let sql = format!(
            "SELECT alert_key FROM security_alerts_sent \
             WHERE channel = $1 AND sent_at > {now} - {}",
            limits.repeat_seconds
        );
        let recent: HashSet<String> =
            db_fetch_all!(db, (String,), sqlx::AssertSqlSafe(sql), channel)?
                .into_iter()
                .map(|(key,)| key)
                .collect();

        let total = (self.total_failures >= limits.total_failed_logins
            && !recent.contains(TOTAL_KEY))
        .then_some(self.total_failures);
        // A message about all failed logins already covers single accounts, so
        // none is sent on its own while that one is recent.
        let accounts = if total.is_none() && recent.contains(TOTAL_KEY) {
            Vec::new()
        } else {
            self.accounts
                .iter()
                .filter(|a| !recent.contains(&account_key(&a.user_id)))
                .cloned()
                .collect()
        };
        let refused = if recent.contains(REFUSED_KEY) {
            Vec::new()
        } else {
            self.refused.clone()
        };
        Ok(Due {
            total,
            accounts,
            refused,
        })
    }
}

/// What one message has to report.
struct Due {
    total: Option<i64>,
    accounts: Vec<AccountCount>,
    refused: Vec<AddressCount>,
}

impl Due {
    fn is_empty(&self) -> bool {
        self.total.is_none() && self.accounts.is_empty() && self.refused.is_empty()
    }

    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.accounts.iter().map(|a| account_key(&a.user_id)).collect();
        if self.total.is_some() {
            keys.push(TOTAL_KEY.to_string());
        }
        if !self.refused.is_empty() {
            keys.push(REFUSED_KEY.to_string());
        }
        keys
    }
}

#[derive(Debug, sqlx::FromRow)]
struct FailureSource {
    ip_address: String,
    failures: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct SignIn {
    email: String,
    ip_address: String,
}

const SUBJECT: &str = "Kyomi security alert: someone may be attacking your server";

/// One block of a message: a heading and its lines.
struct Section {
    heading: String,
    lines: Vec<String>,
}

struct Alert {
    sections: Vec<Section>,
}

/// The first `limit` lines, followed by how many were left out.
fn shorten(lines: Vec<String>, limit: usize) -> Vec<String> {
    let total = lines.len();
    let mut shown: Vec<String> = lines.into_iter().take(limit).collect();
    if total > limit {
        shown.push(format!("and {} more ({total} in all)", total - limit));
    }
    shown
}

impl Alert {
    async fn compose(
        db: &DbPool,
        limits: &SecurityAlertConstants,
        due: &Due,
    ) -> kyomi_core::Result<Self> {
        let now = sql_compat::epoch_now(db.is_postgres());
        let window = limits.window_seconds;
        let minutes = window / 60;
        let mut sections = Vec::new();
        let mut addresses: HashSet<String> = HashSet::new();

        if let Some(total) = due.total {
            let sql = format!(
                "SELECT ip_address, COUNT(*) AS failures FROM auth_failures \
                 WHERE occurred_at > {now} - {window} \
                 GROUP BY ip_address ORDER BY failures DESC, ip_address"
            );
            let sources = db_fetch_all!(db, FailureSource, sqlx::AssertSqlSafe(sql))?;
            addresses.extend(sources.iter().map(|s| s.ip_address.clone()));
            let lines = sources
                .iter()
                .map(|s| format!("{}: {} failed sign-ins", s.ip_address, s.failures))
                .collect();
            sections.push(Section {
                heading: format!(
                    "{total} failed sign-ins in the last {minutes} minutes, from {} addresses",
                    sources.len()
                ),
                lines: shorten(lines, limits.listed_addresses),
            });
        }

        for account in due.accounts.iter().take(limits.listed_addresses) {
            let sql = format!(
                "SELECT ip_address, COUNT(*) AS failures FROM auth_failures \
                 WHERE occurred_at > {now} - {window} AND user_id = $1 \
                 GROUP BY ip_address ORDER BY failures DESC, ip_address"
            );
            let sources = db_fetch_all!(
                db,
                FailureSource,
                sqlx::AssertSqlSafe(sql),
                &account.user_id
            )?;
            addresses.extend(sources.iter().map(|s| s.ip_address.clone()));
            let lines = sources
                .iter()
                .map(|s| format!("from {}: {}", s.ip_address, s.failures))
                .collect();
            sections.push(Section {
                heading: format!(
                    "{} failed sign-ins on the account {} in the last {minutes} minutes",
                    account.failures,
                    account.email.as_deref().unwrap_or(&account.user_id),
                ),
                lines: shorten(lines, limits.listed_addresses),
            });
        }
        if due.accounts.len() > limits.listed_addresses {
            sections.push(Section {
                heading: format!(
                    "{} accounts in all had repeated failed sign-ins",
                    due.accounts.len()
                ),
                lines: Vec::new(),
            });
        }

        if !due.refused.is_empty() {
            addresses.extend(due.refused.iter().map(|a| a.ip_address.clone()));
            let lines = due
                .refused
                .iter()
                .map(|a| format!("{}: {} refused requests", a.ip_address, a.total))
                .collect();
            sections.push(Section {
                heading: format!(
                    "Probing: {} addresses had {} or more refused requests in {minutes} minutes",
                    due.refused.len(),
                    limits.refused_requests_per_address
                ),
                lines: shorten(lines, limits.listed_addresses),
            });
        }

        let signed_in = sign_ins_from(db, limits, &addresses).await?;
        let succeeded = !signed_in.is_empty();
        sections.push(Section {
            heading: if succeeded {
                "Sign-ins that SUCCEEDED from these addresses in the last hour".to_string()
            } else {
                "No sign-in succeeded from these addresses in the last hour".to_string()
            },
            lines: shorten(
                signed_in
                    .iter()
                    .map(|s| format!("{} from {}", s.email, s.ip_address))
                    .collect(),
                limits.listed_addresses,
            ),
        });

        let mut advice = vec![
            "Block the addresses above at your firewall or Cloudflare if you do not know them."
                .to_string(),
        ];
        if succeeded {
            advice.push(
                "Check each successful sign-in with its owner. If it was not them, have them \
                 recover the account, which signs out every other session."
                    .to_string(),
            );
        }
        advice.push("The server log has each request with its address.".to_string());
        sections.push(Section {
            heading: "What to do next".to_string(),
            lines: advice,
        });
        Ok(Self { sections })
    }

    /// Label and value pairs for the email table.
    fn rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for section in &self.sections {
            rows.push((section.heading.clone(), String::new()));
            rows.extend(section.lines.iter().map(|line| (String::new(), line.clone())));
        }
        rows
    }

    fn slack_payload(&self) -> serde_json::Value {
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let mut blocks = vec![serde_json::json!({
            "type": "header",
            "text": { "type": "plain_text", "text": "Kyomi security alert", "emoji": true },
        })];
        blocks.extend(self.sections.iter().map(|section| {
            let mut text = format!("*{}*", escape(&section.heading));
            for line in &section.lines {
                text.push('\n');
                text.push_str(&escape(line));
            }
            // Slack refuses a section longer than 3000 characters.
            let text: String = text.chars().take(3000).collect();
            serde_json::json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } })
        }));
        // Slack allows 50 blocks in a message.
        blocks.truncate(50);
        serde_json::json!({ "text": SUBJECT, "blocks": blocks })
    }
}

/// New sign-ins (not token renewals or connected apps) in the last repeat
/// period from any of `addresses`.
async fn sign_ins_from(
    db: &DbPool,
    limits: &SecurityAlertConstants,
    addresses: &HashSet<String>,
) -> kyomi_core::Result<Vec<SignIn>> {
    let is_pg = db.is_postgres();
    let since = limits.repeat_seconds;
    let recent = if is_pg {
        format!("t.created_at > NOW() - INTERVAL '{since} seconds'")
    } else {
        format!("julianday(t.created_at) > julianday('now', '-{since} seconds')")
    };
    let earlier = if is_pg {
        "e.created_at < t.created_at"
    } else {
        "julianday(e.created_at) < julianday(t.created_at)"
    };
    let sql = format!(
        "SELECT DISTINCT u.email, t.ip_address FROM refresh_tokens t \
         JOIN users u ON u.user_id = t.user_id \
         WHERE {recent} AND t.ip_address IS NOT NULL AND t.oauth_client_id IS NULL \
         AND NOT EXISTS (SELECT 1 FROM refresh_tokens e \
             WHERE e.family_id = t.family_id AND {earlier}) \
         ORDER BY u.email, t.ip_address"
    );
    let rows = db_fetch_all!(db, SignIn, sqlx::AssertSqlSafe(sql))?;
    Ok(rows
        .into_iter()
        .filter(|row| addresses.contains(&row.ip_address))
        .collect())
}
