// SPDX-License-Identifier: AGPL-3.0-or-later

//! Failed logins are limited per account, whatever address they come from.

use futures_util::future::join_all;
use kyomi_core::DbPool;

use super::recording::{
    assertion, device, passkey_login, register_passkey, Fixture, PASSWORD, SECRET, WRONG_PASSWORD,
};
use super::support::{count, execute, on_both_databases, wait_for_count};
use crate::auth_service::*;
use crate::password::VERIFICATIONS;

const TOTP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
/// Not six digits, so it is never the current code.
const WRONG_CODE: &str = "000000x";

/// A different address for every attempt.
fn address(n: usize) -> String {
    format!("198.51.{}.{}", n / 250, n % 250)
}

/// The 15-minute window, less whatever the test itself has taken of it.
fn is_the_window(seconds: u64) -> bool {
    (840..=900).contains(&seconds)
}

/// The answer's kind, so a test can compare sequences of answers.
fn kind(answer: &LoginServiceResult) -> &'static str {
    match answer {
        LoginServiceResult::Success(_) => "success",
        LoginServiceResult::TwoFactorRequired { .. } => "two_factor",
        LoginServiceResult::VerificationRequired { .. } => "verification",
        LoginServiceResult::RateLimited { .. } => "address_limited",
        LoginServiceResult::AccountRateLimited { .. } => "account_limited",
        LoginServiceResult::InvalidCredentials => "invalid",
    }
}

/// One login from an address of its own.
async fn attempt(
    f: &Fixture,
    n: &mut usize,
    email: &str,
    password: &str,
    code: Option<&str>,
) -> &'static str {
    *n += 1;
    kind(&f.login(email, password, code, &address(*n)).await)
}

async fn fail(f: &Fixture, n: &mut usize, email: &str, times: usize) {
    for _ in 0..times {
        assert_eq!(attempt(f, n, email, WRONG_PASSWORD, None).await, "invalid");
    }
}

async fn sixth_wrong_password_is_limited(db: DbPool) {
    let f = Fixture::new(db);
    let id = f.password_user("known@example.com", true).await;
    let mut n = 0;
    fail(&f, &mut n, "known@example.com", 5).await;
    wait_for_count(&f.db, "SELECT COUNT(*) FROM auth_failures", 5).await;
    execute(&f.db, "DELETE FROM auth_failures").await;

    let sixth = f.login("known@example.com", WRONG_PASSWORD, None, &address(100)).await;
    assert!(matches!(
        sixth,
        LoginServiceResult::AccountRateLimited { retry_after_secs } if is_the_window(retry_after_secs)
    ));
    // Exactly one record, with the account.
    wait_for_count(&f.db, "SELECT COUNT(*) FROM auth_failures", 1).await;
    assert_eq!(
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM auth_failures WHERE reason = 'rate_limited' \
                 AND user_id = '{id}'"
            ),
        )
        .await,
        1
    );
    // The right password is refused too, and not even checked.
    VERIFICATIONS.with(|checked| checked.set(0));
    assert_eq!(
        attempt(&f, &mut n, "known@example.com", PASSWORD, None).await,
        "account_limited"
    );
    assert_eq!(VERIFICATIONS.with(std::cell::Cell::get), 0);
}
on_both_databases!(sixth_wrong_password_is_limited);

async fn sixth_wrong_second_factor_is_limited(db: DbPool) {
    let f = Fixture::new(db);
    let id = f.password_user("known@example.com", true).await;
    f.enable_totp(&id, TOTP_SECRET).await;
    let mut n = 0;
    for _ in 0..5 {
        let answer = attempt(&f, &mut n, "known@example.com", PASSWORD, Some(WRONG_CODE)).await;
        assert_eq!(answer, "invalid");
    }
    let answer = attempt(&f, &mut n, "known@example.com", PASSWORD, Some(WRONG_CODE)).await;
    assert_eq!(answer, "account_limited");
}
on_both_databases!(sixth_wrong_second_factor_is_limited);

async fn an_unknown_email_gets_the_same_answers(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    let mut n = 0;
    let mut sequences = Vec::new();
    for email in ["known@example.com", "nobody@example.com"] {
        let mut answers = Vec::new();
        for _ in 0..7 {
            let answer = f.login(email, WRONG_PASSWORD, None, &address(n)).await;
            n += 1;
            if let LoginServiceResult::AccountRateLimited { retry_after_secs } = answer {
                assert!(is_the_window(retry_after_secs), "{email}: {retry_after_secs}");
            }
            answers.push(kind(&answer));
        }
        sequences.push(answers);
    }
    assert_eq!(sequences[0], sequences[1]);
    assert_eq!(sequences[0][4], "invalid");
    assert_eq!(sequences[0][5], "account_limited");
    wait_for_count(
        &f.db,
        "SELECT COUNT(*) FROM auth_failures WHERE unknown_email AND reason = 'rate_limited'",
        2,
    )
    .await;
}
on_both_databases!(an_unknown_email_gets_the_same_answers);

async fn the_wait_is_what_is_left_of_the_window(db: DbPool) {
    let f = Fixture::new(db);
    let mut n = 0;
    fail(&f, &mut n, "nobody@example.com", 1).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    fail(&f, &mut n, "nobody@example.com", 4).await;
    let sixth = f
        .login("nobody@example.com", WRONG_PASSWORD, None, &address(100))
        .await;
    let LoginServiceResult::AccountRateLimited { retry_after_secs } = sixth else {
        panic!("not limited");
    };
    // Counted from the first failure; neither later ones nor refusals move it.
    assert!(retry_after_secs <= 898, "{retry_after_secs}");
}
on_both_databases!(the_wait_is_what_is_left_of_the_window);

async fn a_success_clears_the_count(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    let mut n = 0;
    for _ in 0..3 {
        fail(&f, &mut n, "known@example.com", 4).await;
        assert_eq!(
            attempt(&f, &mut n, "known@example.com", PASSWORD, None).await,
            "success"
        );
    }
}
on_both_databases!(a_success_clears_the_count);

/// A right password that still needs a code is neither a failure nor a
/// sign-in: it does not use up the limit, and it does not reset it.
async fn a_missing_code_neither_counts_nor_clears(db: DbPool) {
    let f = Fixture::new(db);
    let id = f.password_user("known@example.com", true).await;
    f.enable_totp(&id, TOTP_SECRET).await;
    let mut n = 0;
    let email = "known@example.com";
    for _ in 0..8 {
        assert_eq!(attempt(&f, &mut n, email, PASSWORD, None).await, "two_factor");
    }
    for _ in 0..5 {
        assert_eq!(attempt(&f, &mut n, email, PASSWORD, None).await, "two_factor");
        let answer = attempt(&f, &mut n, email, PASSWORD, Some(WRONG_CODE)).await;
        assert_eq!(answer, "invalid");
    }
    assert_eq!(
        attempt(&f, &mut n, email, PASSWORD, None).await,
        "account_limited"
    );
}
on_both_databases!(a_missing_code_neither_counts_nor_clears);

async fn an_unverified_account_and_a_server_error_are_not_failures(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("new@example.com", false).await;
    let broken = f.password_user("broken@example.com", true).await;
    execute(
        &f.db,
        &format!("UPDATE user_auth_methods SET auth_data = '{{}}' WHERE user_id = '{broken}'"),
    )
    .await;
    let mut n = 0;
    for _ in 0..8 {
        assert_eq!(
            attempt(&f, &mut n, "new@example.com", PASSWORD, None).await,
            "verification"
        );
        n += 1;
        let answer = login_with_password_service(LoginWithPasswordParams {
            db: &f.db,
            kv: &f.kv,
            jwt_secret: SECRET,
            email: "broken@example.com",
            password: PASSWORD,
            totp_code: None,
            ip: &address(n),
            device: &device(&address(n)),
        })
        .await;
        assert!(answer.is_err());
    }
    for email in ["new@example.com", "broken@example.com"] {
        let slot = crate::rate_limiter::LoginAccountLimit::new(SECRET, email)
            .take(&f.kv)
            .await
            .expect("take");
        assert_eq!(slot.remaining, 4, "{email}");
    }
}
on_both_databases!(an_unverified_account_and_a_server_error_are_not_failures);

/// An inactive account answers like a wrong password, the limit included.
async fn an_inactive_account_is_limited_like_any_other(db: DbPool) {
    let f = Fixture::new(db);
    let id = f.password_user("gone@example.com", true).await;
    f.deactivate(&id).await;
    let mut n = 0;
    for _ in 0..5 {
        assert_eq!(
            attempt(&f, &mut n, "gone@example.com", PASSWORD, None).await,
            "invalid"
        );
    }
    assert_eq!(
        attempt(&f, &mut n, "gone@example.com", PASSWORD, None).await,
        "account_limited"
    );
}
on_both_databases!(an_inactive_account_is_limited_like_any_other);

async fn attempts_made_at_once_get_no_extra_guesses(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    let addresses: Vec<String> = (0..20).map(address).collect();
    let answers = join_all(
        addresses
            .iter()
            .map(|ip| f.login("known@example.com", WRONG_PASSWORD, None, ip)),
    )
    .await;
    let kinds: Vec<&str> = answers.iter().map(kind).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "invalid").count(), 5, "{kinds:?}");
    assert_eq!(kinds.iter().filter(|k| **k == "account_limited").count(), 15);
}
on_both_databases!(attempts_made_at_once_get_no_extra_guesses);

/// Typed variants of one address share its count and reach the same account.
async fn typed_variants_are_one_account(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    f.password_user("Mixed@Example.com", true).await;
    let mut n = 0;
    for typed in [
        "known@example.com",
        "KNOWN@example.com",
        "  known@example.com",
        "Known@Example.Com  ",
        "known@EXAMPLE.com",
    ] {
        assert_eq!(attempt(&f, &mut n, typed, WRONG_PASSWORD, None).await, "invalid");
    }
    assert_eq!(
        attempt(&f, &mut n, " KNOWN@EXAMPLE.COM ", PASSWORD, None).await,
        "account_limited"
    );
    // An account stored in mixed case is not reached by any typed form, as
    // before: the pages always lowercased what was typed.
    for typed in ["Mixed@Example.com", "mixed@example.com"] {
        assert_eq!(attempt(&f, &mut n, typed, PASSWORD, None).await, "invalid");
    }
}
on_both_databases!(typed_variants_are_one_account);

/// Exhaust the account's password logins from many addresses.
async fn exhaust(f: &Fixture, n: &mut usize, email: &str) {
    fail(f, n, email, 5).await;
    assert_eq!(
        attempt(f, n, email, WRONG_PASSWORD, None).await,
        "account_limited"
    );
}

/// While someone else's guessing limits an account, its owner can still sign
/// in with a passkey, Google, a signup link or recovery, and that sign-in
/// lifts the limit.
async fn the_owner_can_still_sign_in_another_way(db: DbPool) {
    let f = Fixture::new(db);
    let email = "owner@example.com";
    let id = f.password_user(email, true).await;
    crate::user_service::update_terms_acceptance(&f.db, &id, kyomi_core::TERMS_VERSION, false)
        .await
        .expect("terms");
    let mut key = register_passkey(&f.db, &id).await;
    let mut n = 0;

    exhaust(&f, &mut n, email).await;
    let (challenge_id, answer) = assertion(&f, &mut key).await;
    let result = passkey_login(&f, &challenge_id, &answer, "203.0.113.1")
        .await
        .expect("passkey");
    assert!(matches!(result, PasskeyLoginServiceResult::Success(_)));
    assert_eq!(attempt(&f, &mut n, email, PASSWORD, None).await, "success");

    exhaust(&f, &mut n, email).await;
    let result = complete_google_sign_in(GoogleSignIn {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        device: &device("203.0.113.2"),
        frontend_url: "http://localhost",
        encryption_key: &[0u8; 32],
        config: None,
        user_info: serde_json::from_value(serde_json::json!({
            "id": "google-id",
            "email": email,
        }))
        .expect("user info"),
        oauth_continue: None,
    })
    .await
    .expect("google");
    assert!(matches!(result, GoogleOAuthServiceResult::Success { .. }));
    assert_eq!(attempt(&f, &mut n, email, PASSWORD, None).await, "success");

    exhaust(&f, &mut n, email).await;
    let token = crate::token_service::create_verification_token_with_expiry(
        &f.db,
        email,
        "email_verification",
        None,
    )
    .await
    .expect("token");
    let config = kyomi_core::Config::test_config();
    let result = signup_verify_service(SignupVerifyParams {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        token: &token,
        name: None,
        terms_accepted: true,
        marketing_consent: false,
        device: &device("203.0.113.3"),
        config: None,
        notice_route: &crate::notifications::AdminNoticeRoute::from_config(&config),
    })
    .await
    .expect("signup link");
    assert!(matches!(result, SignupVerifyServiceResult::Success(_)));
    assert_eq!(attempt(&f, &mut n, email, PASSWORD, None).await, "success");

    exhaust(&f, &mut n, email).await;
    let token = crate::token_service::create_verification_token_with_expiry(
        &f.db,
        email,
        "account_recovery",
        Some(0.25),
    )
    .await
    .expect("token");
    let RecoveryVerifyServiceResult::Success {
        recovery_session_id,
        ..
    } = recovery_verify_service(&f.db, &f.kv, &token, &device("203.0.113.4"))
        .await
        .expect("recovery")
    else {
        panic!("recovery refused");
    };
    let result = recovery_set_password_service(
        &f.db,
        &f.kv,
        SECRET,
        &recovery_session_id,
        "a-brand-new-password",
        &device("203.0.113.4"),
    )
    .await
    .expect("set password");
    assert!(matches!(result, RecoverySetPasswordServiceResult::Success(_)));
    assert_eq!(
        attempt(&f, &mut n, email, "a-brand-new-password", None).await,
        "success"
    );
}
on_both_databases!(the_owner_can_still_sign_in_another_way);

/// Switching workspace and renewing a session are not sign-ins.
async fn only_a_sign_in_clears_the_count(db: DbPool) {
    let f = Fixture::new(db);
    let email = "known@example.com";
    let id = f.password_user(email, true).await;
    let workspace =
        crate::user_service::create_workspace_for_user(&f.db, &id, None, email, None)
            .await
            .expect("workspace");
    let LoginServiceResult::Success(session) =
        f.login(email, PASSWORD, None, "203.0.113.1").await
    else {
        panic!("sign in");
    };
    let mut n = 0;
    fail(&f, &mut n, email, 4).await;
    crate::session::switch_active_workspace(
        &f.db,
        &f.kv,
        SECRET,
        &session.user,
        &workspace,
        &device("203.0.113.1"),
    )
    .await
    .expect("switch workspace");
    crate::token_refresh::refresh_tokens(
        &f.db,
        SECRET,
        &session.refresh_token,
        &device("203.0.113.1"),
    )
    .await
    .expect("refresh");
    fail(&f, &mut n, email, 1).await;
    assert_eq!(
        attempt(&f, &mut n, email, PASSWORD, None).await,
        "account_limited"
    );
}
on_both_databases!(only_a_sign_in_clears_the_count);

/// The per-address limit is what it was, is checked first, and an attempt it
/// refuses uses none of an account's.
async fn the_address_limit_is_unchanged(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    for n in 0..10 {
        let email = format!("someone{n}@example.com");
        let answer = f.login(&email, WRONG_PASSWORD, None, "203.0.113.1").await;
        assert_eq!(kind(&answer), "invalid");
    }
    for _ in 0..10 {
        let answer = f
            .login("known@example.com", WRONG_PASSWORD, None, "203.0.113.1")
            .await;
        assert_eq!(kind(&answer), "address_limited");
    }
    let mut n = 0;
    fail(&f, &mut n, "known@example.com", 5).await;
}
on_both_databases!(the_address_limit_is_unchanged);

/// Every login answer costs one password check, so its time does not tell
/// whether the email has an account.
async fn every_login_checks_one_password(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    f.user("google@example.com", true).await;
    let gone = f.password_user("gone@example.com", true).await;
    f.deactivate(&gone).await;
    for (n, (email, password)) in [
        ("nobody@example.com", WRONG_PASSWORD),
        ("google@example.com", WRONG_PASSWORD),
        ("known@example.com", WRONG_PASSWORD),
        ("gone@example.com", PASSWORD),
    ]
    .into_iter()
    .enumerate()
    {
        VERIFICATIONS.with(|checked| checked.set(0));
        let answer = f.login(email, password, None, &address(n)).await;
        assert_eq!(kind(&answer), "invalid", "{email}");
        assert_eq!(VERIFICATIONS.with(std::cell::Cell::get), 1, "{email}");
    }
}
on_both_databases!(every_login_checks_one_password);
