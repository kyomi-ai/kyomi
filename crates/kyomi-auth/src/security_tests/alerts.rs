// SPDX-License-Identifier: AGPL-3.0-or-later

//! When alerts are sent, to whom, how often, and what they say.

use kyomi_core::{db_fetch_all, DbPool};
use kyomi_test_tracing::capture_tracing;

use super::support::{count, execute, on_both_databases, route, wait_for_count, MailServer, Slack};
use crate::email_service::EmailService;
use crate::notifications::{notify_signup, AdminNoticeRoute};
use crate::security_alerts::evaluate;
use crate::security_events::{
    prune, record_failed_login, Account, FailureReason, LoginMethod, RefusedTally,
};
use crate::token_service::DeviceInfo;

fn device(ip: &str) -> DeviceInfo {
    DeviceInfo {
        user_agent: None,
        ip_address: Some(ip.to_string()),
        country_code: None,
        oauth_client_id: None,
    }
}

async fn user(db: &DbPool, email: &str) -> String {
    crate::user_service::create_user(db, email, Some("Test"), true)
        .await
        .expect("create user")
        .user_id
}

/// Record failed logins through the recorder the login paths use, and wait for
/// them to be written.
async fn fail_logins(db: &DbPool, account: Account<'_>, ip: &str, times: i64) {
    let before = count(db, "SELECT COUNT(*) FROM auth_failures").await;
    for _ in 0..times {
        record_failed_login(
            db,
            LoginMethod::Password,
            FailureReason::WrongPassword,
            account,
            &device(ip),
        );
    }
    wait_for_count(db, "SELECT COUNT(*) FROM auth_failures", before + times).await;
}

async fn refuse(db: &DbPool, ip: &str, times: usize) {
    let tally = RefusedTally::default();
    for _ in 0..times {
        tally.record(ip, None);
    }
    tally.flush(db).await;
}

struct Receivers {
    slack: Slack,
    mail: MailServer,
    route: AdminNoticeRoute,
    service: EmailService,
}

impl Receivers {
    async fn start() -> Self {
        let slack = Slack::start().await;
        let mail = MailServer::start().await;
        let route = route(Some(slack.url()));
        let service = mail.service();
        Self {
            slack,
            mail,
            route,
            service,
        }
    }

    async fn evaluate(&self, db: &DbPool, holder: &str) {
        evaluate(db, &self.route, &self.service, holder)
            .await
            .expect("evaluate");
    }

    /// The number of messages on Slack and by mail.
    async fn sent(&self) -> (usize, usize) {
        (self.slack.messages().await.len(), self.mail.messages().len())
    }
}

async fn ten_failures_on_one_account_send_one_message_each(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;

    fail_logins(&db, Account::Id(&id), "198.51.100.7", 9).await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (0, 0));

    fail_logins(&db, Account::Id(&id), "198.51.100.7", 1).await;
    // Both replicas look at once.
    tokio::join!(r.evaluate(&db, "replica-a"), r.evaluate(&db, "replica-b"));
    assert_eq!(r.sent().await, (1, 1));

    fail_logins(&db, Account::Id(&id), "198.51.100.7", 20).await;
    r.evaluate(&db, "replica-b").await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (1, 1));

    let slack = r.slack.messages().await.remove(0);
    let mail = r.mail.messages().remove(0);
    assert_eq!(mail.recipient, "owner@example.com");
    for text in [
        slack.as_str(),
        mail.body.as_str(),
    ] {
        assert!(text.contains("10 failed sign-ins on the account target@example.com"), "{text}");
        assert!(text.contains("198.51.100.7"), "{text}");
        assert!(text.contains("No sign-in succeeded from these addresses"), "{text}");
        assert!(text.contains("What to do next"), "{text}");
    }
}
on_both_databases!(ten_failures_on_one_account_send_one_message_each);

async fn a_success_from_an_attacking_address_is_named(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    let victim = crate::user_service::get_user_by_email(&db, "target@example.com")
        .await
        .expect("lookup")
        .expect("user");
    let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
    crate::session::create_authenticated_session(&db, &kv, "secret", &victim, &device("198.51.100.7"))
        .await
        .expect("session");

    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    r.evaluate(&db, "replica-a").await;

    let slack = r.slack.messages().await.remove(0);
    assert!(slack.contains("SUCCEEDED"), "{slack}");
    assert!(slack.contains("target@example.com from 198.51.100.7"), "{slack}");
}
on_both_databases!(a_success_from_an_attacking_address_is_named);

async fn fifty_failures_in_total_send_one_message(db: DbPool) {
    let r = Receivers::start().await;
    fail_logins(&db, Account::Email("nobody@example.com"), "198.51.100.1", 49).await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (0, 0));

    fail_logins(&db, Account::Unnamed, "198.51.100.2", 1).await;
    r.evaluate(&db, "replica-a").await;
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (1, 1));
    let body = r.mail.messages().remove(0).body;
    assert!(body.contains("50 failed sign-ins in the last 15 minutes, from 2 addresses"), "{body}");
    assert!(!body.contains("nobody@example.com"), "{body}");
}
on_both_databases!(fifty_failures_in_total_send_one_message);

/// Ten failures on each of thirty accounts, evaluated after each account.
///
/// Exactly five messages: one for each of the first four accounts; a fifth
/// when the fifth account takes the total to 50, covering both conditions; then
/// none, because a total message is recent and accounts send nothing on their
/// own after it.
async fn an_attack_on_thirty_accounts_sends_five_messages(db: DbPool) {
    let r = Receivers::start().await;
    for n in 0..30 {
        let id = user(&db, &format!("user{n}@example.com")).await;
        fail_logins(&db, Account::Id(&id), "198.51.100.9", 10).await;
        r.evaluate(&db, "replica-a").await;
    }
    assert_eq!(r.sent().await, (5, 5));
    let fifth = r.mail.messages().remove(4).body;
    assert!(fifth.contains("50 failed sign-ins in the last"), "{fifth}");
    assert!(fifth.contains("user4@example.com"), "{fifth}");
}
on_both_databases!(an_attack_on_thirty_accounts_sends_five_messages);

async fn refused_requests_send_one_message_listing_addresses_largest_first(db: DbPool) {
    let r = Receivers::start().await;
    refuse(&db, "198.51.100.1", 299).await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (0, 0));

    // Two replicas' counts for one address add up.
    refuse(&db, "198.51.100.1", 1).await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (1, 1));
    let first = r.mail.messages().remove(0).body;
    assert!(first.contains("198.51.100.1: 300 refused requests"), "{first}");

    execute(&db, "UPDATE security_alerts_sent SET sent_at = sent_at - 3601").await;
    for n in 2..31 {
        refuse(&db, &format!("198.51.100.{n}"), 300 + n).await;
    }
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (2, 2));
    let second = r.mail.messages().remove(1).body;
    assert!(second.contains("30 addresses had 300 or more"), "{second}");
    assert!(second.contains("and 10 more (30 in all)"), "{second}");
    let largest = second.find("198.51.100.30: 330").expect("largest listed");
    let next = second.find("198.51.100.29: 329").expect("next listed");
    assert!(largest < next);
}
on_both_databases!(refused_requests_send_one_message_listing_addresses_largest_first);

async fn a_condition_that_continues_is_reported_again_after_an_hour(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    r.evaluate(&db, "replica-a").await;

    execute(&db, "UPDATE security_alerts_sent SET sent_at = sent_at - 3500").await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (1, 1));

    execute(&db, "UPDATE security_alerts_sent SET sent_at = sent_at - 101").await;
    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (2, 2));
}
on_both_databases!(a_condition_that_continues_is_reported_again_after_an_hour);

async fn failures_older_than_the_window_do_not_count(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 9).await;
    execute(&db, "UPDATE auth_failures SET occurred_at = occurred_at - 901").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 1).await;
    refuse(&db, "198.51.100.7", 300).await;
    execute(&db, "UPDATE refused_requests SET minute_start = minute_start - 960").await;

    r.evaluate(&db, "replica-a").await;
    assert_eq!(r.sent().await, (0, 0));
}
on_both_databases!(failures_older_than_the_window_do_not_count);

async fn another_replica_takes_over_from_one_that_died(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    // A replica took the lease and died before delivering anything.
    execute(
        &db,
        "INSERT INTO security_alert_lease (name, holder, expires_at) \
         VALUES ('evaluator', 'dead', 9999999999)",
    )
    .await;
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (0, 0));

    execute(&db, "UPDATE security_alert_lease SET expires_at = 1").await;
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (1, 1));
}
on_both_databases!(another_replica_takes_over_from_one_that_died);

async fn only_what_the_dead_replica_had_not_sent_is_sent(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    // It delivered to Slack, recorded that, and died.
    execute(
        &db,
        &format!(
            "INSERT INTO security_alerts_sent (alert_key, channel, sent_at) \
             VALUES ('account:{id}', 'slack', 9999999999)"
        ),
    )
    .await;
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (0, 1));
}
on_both_databases!(only_what_the_dead_replica_had_not_sent_is_sent);

async fn a_failing_channel_is_logged_and_retried_alone(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    let logs = capture_tracing();

    evaluate(&db, &r.route, &r.mail.unreachable_service(), "replica-a")
        .await
        .expect("evaluate");
    assert_eq!(r.sent().await, (1, 0));
    assert!(logs.has_message_containing(tracing::Level::ERROR, "Failed to send security alert"));

    // The lease paces the retry.
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (1, 0));
    execute(&db, "UPDATE security_alert_lease SET expires_at = 1").await;
    r.evaluate(&db, "replica-b").await;
    assert_eq!(r.sent().await, (1, 1));
}
on_both_databases!(a_failing_channel_is_logged_and_retried_alone);

fn config(self_hosted: bool, support_email_set: bool) -> kyomi_core::Config {
    let mut config = kyomi_core::Config::test_config();
    config.self_hosted = self_hosted;
    config.support_email_set = support_email_set;
    if support_email_set {
        config.support_email = "operator@example.com".to_string();
    }
    config
}

async fn a_self_hosted_server_mails_attack_data_only_to_its_own_address(db: DbPool) {
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    let mail = MailServer::start().await;
    let service = mail.service();

    let route = AdminNoticeRoute::from_config(&config(true, false));
    evaluate(&db, &route, &service, "replica-a").await.expect("evaluate");
    assert!(mail.messages().is_empty());

    let route = AdminNoticeRoute::from_config(&config(true, true));
    evaluate(&db, &route, &service, "replica-a").await.expect("evaluate");
    assert_eq!(mail.messages()[0].recipient, "operator@example.com");
}
on_both_databases!(a_self_hosted_server_mails_attack_data_only_to_its_own_address);

#[tokio::test]
async fn signup_notices_follow_the_same_recipient_rule() {
    let _ = kyomi_core::constants::load_with_fallback();
    let mail = MailServer::start().await;
    let service = mail.service();
    let recipients = || -> Vec<String> { mail.messages().into_iter().map(|m| m.recipient).collect() };

    for (config, expected) in [
        (config(true, false), None),
        (config(true, true), Some("operator@example.com")),
        (config(false, false), Some("support@kyomi.ai")),
    ] {
        let before = recipients().len();
        let route = AdminNoticeRoute::from_config(&config);
        notify_signup(&route, &service, "new@example.com", "New", "user-1").await;
        assert_eq!(
            recipients()[before..],
            expected.map(str::to_string).into_iter().collect::<Vec<_>>()[..],
        );
    }
}

async fn records_past_their_retention_are_removed(db: DbPool) {
    fail_logins(&db, Account::Unnamed, "198.51.100.1", 1).await;
    fail_logins(&db, Account::Unnamed, "198.51.100.2", 1).await;
    refuse(&db, "198.51.100.1", 1).await;
    refuse(&db, "198.51.100.2", 1).await;
    let age = |days: i64| days * 86_400;
    execute(
        &db,
        &format!(
            "UPDATE auth_failures SET occurred_at = occurred_at - CASE ip_address \
             WHEN '198.51.100.1' THEN {} ELSE {} END",
            age(31),
            age(29)
        ),
    )
    .await;
    execute(
        &db,
        &format!(
            "UPDATE refused_requests SET minute_start = minute_start - CASE ip_address \
             WHEN '198.51.100.1' THEN {} ELSE {} END",
            age(2),
            3600
        ),
    )
    .await;
    execute(
        &db,
        "INSERT INTO security_alerts_sent (alert_key, channel, sent_at) \
         VALUES ('old', 'slack', 1), ('total', 'slack', 9999999999)",
    )
    .await;

    prune(&db).await.expect("prune");

    for (table, column) in [("auth_failures", "ip_address"), ("refused_requests", "ip_address")] {
        let kept = db_fetch_all!(
            &db,
            (String,),
            sqlx::AssertSqlSafe(format!("SELECT {column} FROM {table}"))
        )
        .expect("rows");
        assert_eq!(kept, vec![("198.51.100.2".to_string(),)], "{table}");
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM security_alerts_sent").await, 1);
}
on_both_databases!(records_past_their_retention_are_removed);

/// Headings and lines are their own rows, not the label and value of a table.
async fn the_alert_email_reads_as_headings_and_lines(db: DbPool) {
    let r = Receivers::start().await;
    let id = user(&db, "target@example.com").await;
    fail_logins(&db, Account::Id(&id), "198.51.100.7", 10).await;
    r.evaluate(&db, "replica-a").await;

    let body = r.mail.messages()[0].body.clone();
    let lines: Vec<&str> = body.lines().collect();
    for line in ["What to do next", "from 198.51.100.7: 10"] {
        assert!(lines.contains(&line), "no line `{line}` in {body}");
    }
    assert!(!lines.iter().any(|line| line.starts_with(": ")), "{body}");
    assert!(body.contains("<td colspan=3D\"2\""), "{body}");
}
on_both_databases!(the_alert_email_reads_as_headings_and_lines);

/// A flood of made-up refresh tokens is looked up together and counted as one
/// row per address and minute, leaving out the token Kyomi did issue.
async fn many_presented_refresh_tokens_are_counted_together(db: DbPool) {
    let id = user(&db, "target@example.com").await;
    execute(
        &db,
        &format!(
            "INSERT INTO refresh_tokens (token_id, user_id, token_hash, family_id, expires_at) \
             VALUES ('t1', '{id}', 'issued-hash', 'f1', CURRENT_TIMESTAMP)"
        ),
    )
    .await;
    let tally = RefusedTally::default();
    for i in 0..1200 {
        tally.record("198.51.100.7", Some(format!("made-up-{i}")));
    }
    tally.record("198.51.100.7", Some("issued-hash".to_string()));
    tally.flush(&db).await;

    assert_eq!(
        count(&db, "SELECT CAST(SUM(request_count) AS BIGINT) FROM refused_requests").await,
        1200
    );
    // One row, or two if the minute turned while recording.
    assert!(count(&db, "SELECT COUNT(*) FROM refused_requests").await <= 2);
}
on_both_databases!(many_presented_refresh_tokens_are_counted_together);
