// SPDX-License-Identifier: AGPL-3.0-or-later

//! Admin notification helpers (Slack + email) for signups and security alerts.
//!
//! These live in `kyomi-auth` (shared service layer) so that both the REST
//! server routes and Leptos server functions can call them without circular
//! dependencies.

use crate::email_service::EmailService;

/// Where operator notices (signups, security alerts) are delivered.
///
/// The only way to build one is from the [`kyomi_core::Config`], so every
/// notice obeys the same rule about who may receive people's data — see
/// [`kyomi_core::Config::admin_notice_email`].
#[derive(Clone, Debug)]
pub struct AdminNoticeRoute {
    slack_webhook_url: Option<String>,
    email: Option<String>,
}

impl AdminNoticeRoute {
    pub fn from_config(config: &kyomi_core::Config) -> Self {
        Self {
            slack_webhook_url: config
                .slack_feedback_webhook_url
                .clone()
                .filter(|url| !url.is_empty()),
            email: config.admin_notice_email().map(str::to_string),
        }
    }

    /// The configured Slack webhook, if any.
    pub(crate) fn slack_webhook_url(&self) -> Option<&str> {
        self.slack_webhook_url.as_deref()
    }

    /// The address email notices go to, if this server sends them.
    pub(crate) fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }
}

/// POST a payload to a Slack incoming webhook.
pub(crate) async fn post_slack_webhook(
    webhook_url: &str,
    payload: &serde_json::Value,
) -> kyomi_core::Result<()> {
    let http = crate::http_client()?;
    let response = http
        .post(webhook_url)
        .json(payload)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            // The request URL is the webhook secret: keep it out of the error.
            kyomi_core::Error::Internal(format!("Slack webhook POST failed: {}", e.without_url()))
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(kyomi_core::Error::Internal(format!(
            "Slack webhook returned {status}: {body}"
        )));
    }
    Ok(())
}

/// Send Slack + email notifications for a new user signup.
///
/// Fire-and-forget — callers typically wrap this in `tokio::spawn`.
/// Gracefully handles missing config (logs and continues, never errors).
pub async fn notify_signup(
    route: &AdminNoticeRoute,
    email_service: &EmailService,
    email: &str,
    name: &str,
    user_id: &str,
) {
    // Slack notification
    if let Err(e) = send_signup_slack(route.slack_webhook_url(), email, name, user_id).await {
        tracing::error!(
            user_id = %user_id,
            error = %e,
            "Failed to send signup Slack notification"
        );
    }

    // Email notification to support
    if let Some(support_email) = route.email() {
        send_signup_email(email_service, support_email, email, name, user_id).await;
    }
}

/// Send a Slack webhook notification for a new signup.
async fn send_signup_slack(
    webhook_url: Option<&str>,
    email: &str,
    name: &str,
    user_id: &str,
) -> kyomi_core::Result<()> {
    let webhook_url = match webhook_url {
        Some(url) => url,
        None => {
            tracing::debug!(
                "SLACK_FEEDBACK_WEBHOOK_URL not configured, skipping signup notification"
            );
            return Ok(());
        }
    };

    let name_display = if name.is_empty() {
        "Not provided"
    } else {
        name
    };

    let blocks = serde_json::json!([
        {
            "type": "header",
            "text": {
                "type": "plain_text",
                "text": "🎉 New User Signup!",
                "emoji": true,
            }
        },
        {
            "type": "section",
            "fields": [
                {"type": "mrkdwn", "text": format!("*Email:*\n{email}")},
                {"type": "mrkdwn", "text": format!("*Name:*\n{name_display}")},
            ]
        },
        {
            "type": "context",
            "elements": [
                {
                    "type": "mrkdwn",
                    "text": format!(
                        "User ID: `{user_id}` | {}",
                        chrono::Utc::now().format("%Y-%m-%d %H:%M UTC")
                    ),
                }
            ]
        }
    ]);

    let payload = serde_json::json!({
        "text": format!("🎉 New user signup: {email}"),
        "blocks": blocks,
    });

    post_slack_webhook(webhook_url, &payload).await?;

    tracing::info!(user_id = %user_id, email = %email, "Slack signup notification sent");
    Ok(())
}

/// Send an email notification to the support address for a new signup.
async fn send_signup_email(
    email_svc: &EmailService,
    support_email: &str,
    email: &str,
    name: &str,
    user_id: &str,
) {
    if !email_svc.is_configured() {
        return;
    }

    let name_display = if name.is_empty() {
        "Not provided"
    } else {
        name
    };
    let subject = format!("New user signup: {email}");

    let sections: Vec<(&str, &str)> = vec![
        ("Email", email),
        ("Name", name_display),
        ("User ID", user_id),
    ];

    let result = email_svc
        .send_admin_notification(support_email, &subject, &sections, Some(email))
        .await;

    match result {
        Ok(()) => {
            tracing::info!(user_id = %user_id, "Signup email notification sent to {support_email}");
        }
        Err(e) => {
            tracing::error!(
                user_id = %user_id,
                recipient = %support_email,
                error = %e,
                "Failed to send signup email notification"
            );
        }
    }
}
