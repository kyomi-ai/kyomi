// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::alert::FailureEmailParams;
use chrono::Utc;

fn params<'a>(mode: WatchMode) -> FailureEmailParams<'a> {
    FailureEmailParams {
        watch_name: "Daily Revenue",
        watch_id: "w1",
        workspace_id: "ws-1",
        timezone: Some("Australia/Sydney"),
        mode,
        reason: "The watch stopped because its queries or tools kept failing.",
        execution_id: 42,
        started_at: "2026-10-04T22:00:00Z".parse().unwrap(),
        frontend_url: "https://app.kyomi.ai",
    }
}

#[test]
fn report_failure_email_says_there_is_no_report_for_this_run() {
    let (subject, html) = build_watch_failure_email(&params(WatchMode::Report));
    assert_eq!(subject, "⚠️ Watch failed: Daily Revenue");
    assert!(html.contains("<h1>Watch failed</h1>"));
    assert!(
        html.contains(
            "Your watch &quot;Daily Revenue&quot; failed twice in a row, so there is no report for this run."
        ) || html.contains(
            "Your watch \"Daily Revenue\" failed twice in a row, so there is no report for this run."
        ),
        "{html}"
    );
    assert!(html.contains("The watch stopped because its queries or tools kept failing."));
    assert!(html.contains("2026-10-05 09:00 +11:00 Australia/Sydney"));
    assert!(html.contains("watch=w1&amp;run=42&amp;workspace=ws-1"));
    assert!(html.contains("View Run in Kyomi"));
    assert!(html.contains("@media (prefers-color-scheme: dark)"));
    assert!(!html.contains("FAILED"));
    assert!(!html.contains("⚠️"), "the emoji belongs in the subject only");
    assert!(!html.contains("style=\"color:"), "text colors belong in class rules: {html}");
}

#[test]
fn alert_failure_email_says_it_could_not_check_for_you() {
    let (_, html) = build_watch_failure_email(&params(WatchMode::Alert));
    assert!(html.contains(
        "Your watch \"Daily Revenue\" failed twice in a row, so it could not check for you."
    ));
}

#[test]
fn failure_email_says_why_you_got_it_once_and_darkens_the_card_border() {
    let (_, html) = build_watch_failure_email(&params(WatchMode::Report));
    assert_eq!(html.matches("because you created").count(), 1, "{html}");
    assert!(
        html.contains(
            ".details { background-color: #24201E !important; border-color: #2E2925 !important; }"
        ),
        "{html}"
    );
}

#[test]
fn failure_email_escapes_watch_name_and_reason_and_encodes_query_values() {
    let mut p = params(WatchMode::Report);
    p.watch_name = "<img src=x onerror=\"void(0)\"> & Co";
    p.reason = "<script>alert(1)</script>";
    p.watch_id = "watch/a&b";
    p.workspace_id = "ws 1";
    let (subject, html) = build_watch_failure_email(&p);
    assert!(subject.contains("<img src=x onerror=\"void(0)\"> & Co"));
    assert!(!html.contains("<img src=x"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("&lt;img src=x onerror=&quot;void(0)&quot;&gt; &amp; Co"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(html.contains("watch=watch%2Fa%26b&amp;run=42&amp;workspace=ws+1"));
}

#[tokio::test]
async fn failure_email_is_sent_to_the_creator_over_mail() {
    let mail = kyomi_auth::test_mail::MailServer::start().await;
    let watch = Watch {
        watch_id: "w1".into(),
        workspace_id: "ws-1".into(),
        created_by: "user-1".into(),
        name: "Daily Revenue".into(),
        prompt: "Check revenue".into(),
        schedule: "0 9 * * *".into(),
        timezone: None,
        mode: WatchMode::Report,
        datasource_hints: None,
        queries: None,
        alert_emails: None,
        alert_emails_enabled: false,
        enabled: true,
        last_run_at: None,
        last_run_status: None,
        next_run_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    send_watch_failure_email(
        &mail.service(),
        &watch,
        42,
        "2026-10-04T22:00:00Z".parse().unwrap(),
        "The watch could not complete its run.",
        "creator@test.local",
        "https://app.kyomi.ai",
    )
    .await
    .expect("send");
    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].recipient, "creator@test.local");
    assert!(messages[0].body.contains("Watch failed"));
    assert!(messages[0].body.contains("The watch could not complete its run."));
}
