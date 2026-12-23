// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every failed or refused login, through the real services, leaves one record
//! with the right reason and address; a successful one leaves none.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use kyomi_core::kv_store_memory::InMemoryKVStore;
use kyomi_core::{db_execute, db_fetch_all, DbPool, KVPool};
use kyomi_test_tracing::capture_tracing;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_authenticator_rs::prelude::WebauthnAuthenticator as _;
use webauthn_rs::prelude::Url;

use super::support::{count, execute, on_both_databases, wait_for_count};
use crate::auth_service::tests::{test_webauthn, LOGIN_ASSERTION_JSON, REGISTER_CREDENTIAL_JSON};
use crate::auth_service::*;
use crate::token_service::DeviceInfo;
use crate::webauthn_challenge_purpose as purpose;

pub(super) const SECRET: &str = "test-secret";
pub(super) const PASSWORD: &str = "correct-horse-battery";
pub(super) const WRONG_PASSWORD: &str = "wrong-password-typed";

#[derive(Debug, sqlx::FromRow, Clone, PartialEq, Eq)]
pub(super) struct Record {
    method: String,
    reason: String,
    ip_address: String,
    country_code: Option<String>,
    user_id: Option<String>,
    unknown_email: bool,
}

pub(super) struct Fixture {
    pub(super) db: DbPool,
    pub(super) kv: KVPool,
    records: usize,
}

pub(super) fn device(ip: &str) -> DeviceInfo {
    DeviceInfo {
        user_agent: None,
        ip_address: Some(ip.to_string()),
        country_code: Some("NL".to_string()),
        oauth_client_id: None,
    }
}

impl Fixture {
    pub(super) fn new(db: DbPool) -> Self {
        Self {
            db,
            kv: InMemoryKVStore::new_pool(),
            records: 0,
        }
    }

    pub(super) async fn user(&self, email: &str, verified: bool) -> String {
        crate::user_service::create_user(&self.db, email, Some("Test"), verified)
            .await
            .expect("create user")
            .user_id
    }

    pub(super) async fn password_user(&self, email: &str, verified: bool) -> String {
        let id = self.user(email, verified).await;
        let hash = crate::password::hash_password(PASSWORD).expect("hash");
        crate::user_service::upsert_auth_method(
            &self.db,
            &id,
            "password",
            &serde_json::json!({ "hash": hash }),
        )
        .await
        .expect("password method");
        id
    }

    pub(super) async fn enable_totp(&self, user_id: &str, secret: &str) {
        crate::user_service::upsert_auth_method(
            &self.db,
            user_id,
            "totp",
            &serde_json::json!({ "secret": secret }),
        )
        .await
        .expect("totp method");
    }

    pub(super) async fn deactivate(&self, user_id: &str) {
        db_execute!(
            &self.db,
            "UPDATE users SET active = $1 WHERE user_id = $2",
            false,
            user_id
        )
        .expect("deactivate");
    }

    pub(super) async fn login(&self, email: &str, password: &str, code: Option<&str>, ip: &str) -> LoginServiceResult {
        login_with_password_service(LoginWithPasswordParams {
            db: &self.db,
            kv: &self.kv,
            jwt_secret: SECRET,
            email,
            password,
            totp_code: code,
            ip,
            device: &device(ip),
        })
        .await
        .expect("login service")
    }

    /// Wait for the one record the last attempt left.
    pub(super) async fn expect_record(
        &mut self,
        method: &str,
        reason: &str,
        ip: &str,
        user_id: Option<&str>,
        unknown_email: bool,
    ) {
        self.records += 1;
        wait_for_count(&self.db, "SELECT COUNT(*) FROM auth_failures", self.records as i64).await;
        let rows = db_fetch_all!(
            &self.db,
            Record,
            "SELECT method, reason, ip_address, country_code, user_id, unknown_email \
             FROM auth_failures WHERE ip_address = $1",
            ip
        )
        .expect("records");
        let wanted = Record {
            method: method.to_string(),
            reason: reason.to_string(),
            ip_address: ip.to_string(),
            country_code: Some("NL".to_string()),
            user_id: user_id.map(str::to_string),
            unknown_email,
        };
        assert_eq!(rows, vec![wanted], "records from {ip}");
        execute(&self.db, "DELETE FROM auth_failures").await;
        self.records = 0;
    }
}

async fn password_refusals(db: DbPool) {
    let mut f = Fixture::new(db);
    let logs = capture_tracing();
    let id = f.password_user("known@example.com", true).await;
    let google_only = f.user("google@example.com", true).await;
    let unverified = f.password_user("new@example.com", false).await;

    f.login("nobody@example.com", WRONG_PASSWORD, None, "203.0.113.1").await;
    f.expect_record("password", "unknown_email", "203.0.113.1", None, true).await;

    f.login("google@example.com", WRONG_PASSWORD, None, "203.0.113.2").await;
    f.expect_record("password", "no_password", "203.0.113.2", Some(&google_only), false).await;

    f.login("known@example.com", WRONG_PASSWORD, None, "203.0.113.3").await;
    f.expect_record("password", "wrong_password", "203.0.113.3", Some(&id), false).await;

    f.login("new@example.com", PASSWORD, None, "203.0.113.4").await;
    f.expect_record("password", "unverified", "203.0.113.4", Some(&unverified), false).await;

    let secret = crate::totp::generate_secret();
    crate::user_service::upsert_auth_method(
        &f.db,
        &id,
        "totp",
        &serde_json::json!({ "secret": secret }),
    )
    .await
    .expect("totp method");
    // Asking for the code is not a failure.
    assert!(matches!(
        f.login("known@example.com", PASSWORD, None, "203.0.113.5").await,
        LoginServiceResult::TwoFactorRequired { .. }
    ));
    f.login("known@example.com", PASSWORD, Some("abcdef"), "203.0.113.6").await;
    f.expect_record("password", "wrong_second_factor", "203.0.113.6", Some(&id), false).await;

    // Ten attempts exhaust the address's rate limit.
    for _ in 0..10 {
        f.login("nobody@example.com", WRONG_PASSWORD, None, "203.0.113.7").await;
    }
    wait_for_count(&f.db, "SELECT COUNT(*) FROM auth_failures", 10).await;
    execute(&f.db, "DELETE FROM auth_failures").await;
    assert!(matches!(
        f.login("known@example.com", WRONG_PASSWORD, None, "203.0.113.7").await,
        LoginServiceResult::RateLimited { .. }
    ));
    f.expect_record("password", "rate_limited", "203.0.113.7", Some(&id), false).await;
    f.login("nobody@example.com", WRONG_PASSWORD, None, "203.0.113.7").await;
    f.expect_record("password", "rate_limited", "203.0.113.7", None, true).await;

    // Nothing typed reaches the log.
    for (_, line) in logs.events() {
        for typed in [PASSWORD, WRONG_PASSWORD, "nobody@example.com", "abcdef"] {
            assert!(!line.contains(typed), "log line contains {typed}: {line}");
        }
    }
}
on_both_databases!(password_refusals);

async fn a_successful_login_leaves_no_record(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.password_user("known@example.com", true).await;

    assert!(matches!(
        f.login("known@example.com", PASSWORD, None, "203.0.113.1").await,
        LoginServiceResult::Success(_)
    ));
    // A later failure is written, so an earlier success record would be too.
    f.login("known@example.com", WRONG_PASSWORD, None, "203.0.113.2").await;
    f.expect_record("password", "wrong_password", "203.0.113.2", Some(&id), false).await;
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM auth_failures").await, 0);
}
on_both_databases!(a_successful_login_leaves_no_record);

async fn an_inactive_account_cannot_sign_in_with_a_password(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.password_user("gone@example.com", true).await;
    f.deactivate(&id).await;

    assert!(matches!(
        f.login("gone@example.com", PASSWORD, None, "203.0.113.1").await,
        LoginServiceResult::InvalidCredentials
    ));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("password", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_sign_in_with_a_password);

pub(super) struct Passkey {
    authenticator: SoftPasskey,
    credential_id: Vec<u8>,
}

/// Register a real passkey for the user, as the account settings page does.
pub(super) async fn register_passkey(db: &DbPool, user_id: &str) -> Passkey {
    let webauthn = test_webauthn();
    let origin = Url::parse("http://localhost:8080").expect("origin");
    let (mut challenge, state) = crate::webauthn::start_registration(
        &webauthn,
        uuid::Uuid::new_v4(),
        "key@example.com",
        "Key",
        None,
    )
    .expect("start registration");
    let mut authenticator = SoftPasskey::new(true);
    // The software authenticator has no resident keys to offer.
    if let Some(selection) = &mut challenge.public_key.authenticator_selection {
        selection.resident_key = None;
        selection.require_resident_key = false;
        selection.authenticator_attachment = None;
    }
    let credential = authenticator
        .do_registration(origin, challenge)
        .expect("register");
    let passkey = crate::webauthn::finish_registration(&webauthn, &credential, &state)
        .expect("finish registration");
    let credential_id: Vec<u8> = passkey.cred_id().to_vec();
    let json = serde_json::to_value(&passkey).expect("serialize passkey");
    crate::user_service::add_passkey_to_user(
        db,
        user_id,
        &URL_SAFE_NO_PAD.encode(&credential_id),
        "unused",
        0,
        "Soft key",
        &json,
    )
    .await
    .expect("store passkey");
    Passkey {
        authenticator,
        credential_id,
    }
}

/// A login challenge and the assertion the passkey answers it with.
pub(super) async fn assertion(f: &Fixture, passkey: &mut Passkey) -> (String, String) {
    let webauthn = test_webauthn();
    let (mut challenge, state) =
        crate::webauthn::start_discoverable_authentication(&webauthn).expect("challenge");
    let id = crate::redis_ops::generate_token();
    crate::redis_ops::store_webauthn_challenge(
        &f.kv,
        &id,
        &serde_json::json!({
            "discoverable_state": serde_json::to_value(&state).expect("state"),
            "purpose": purpose::PASSKEY_LOGIN,
        }),
    )
    .await
    .expect("store challenge");
    // The software authenticator has no resident keys, so name the credential.
    challenge.public_key.allow_credentials = vec![serde_json::from_value(serde_json::json!({
        "type": "public-key",
        "id": URL_SAFE_NO_PAD.encode(&passkey.credential_id),
    }))
    .expect("allow list")];
    let response = passkey
        .authenticator
        .do_authentication(
            Url::parse("http://localhost:8080").expect("origin"),
            challenge,
        )
        .expect("authenticate");
    (id, serde_json::to_string(&response).expect("assertion"))
}

pub(super) async fn passkey_login(
    f: &Fixture,
    challenge_id: &str,
    assertion_json: &str,
    ip: &str,
) -> kyomi_core::Result<PasskeyLoginServiceResult> {
    passkey_login_complete_service(PasskeyLoginCompleteParams {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        webauthn: &test_webauthn(),
        challenge_id,
        assertion_json,
        ip,
        device: &device(ip),
    })
    .await
}

async fn challenge(f: &Fixture, data: serde_json::Value) -> String {
    let id = crate::redis_ops::generate_token();
    crate::redis_ops::store_webauthn_challenge(&f.kv, &id, &data)
        .await
        .expect("store challenge");
    id
}

async fn passkey_refusals(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("key@example.com", true).await;
    let mut key = register_passkey(&f.db, &id).await;

    assert!(passkey_login(&f, "x", "not json", "203.0.113.1").await.is_err());
    f.expect_record("passkey", "malformed_request", "203.0.113.1", None, false).await;

    passkey_login(&f, "missing", LOGIN_ASSERTION_JSON, "203.0.113.2").await.expect("service");
    f.expect_record("passkey", "invalid_challenge", "203.0.113.2", None, false).await;

    let wrong = challenge(&f, serde_json::json!({ "purpose": purpose::PASSKEY_RECOVERY })).await;
    passkey_login(&f, &wrong, LOGIN_ASSERTION_JSON, "203.0.113.3").await.expect("service");
    f.expect_record("passkey", "invalid_challenge", "203.0.113.3", None, false).await;

    let unknown = challenge(&f, serde_json::json!({ "purpose": purpose::PASSKEY_LOGIN })).await;
    passkey_login(&f, &unknown, LOGIN_ASSERTION_JSON, "203.0.113.4").await.expect("service");
    f.expect_record("passkey", "unknown_passkey", "203.0.113.4", None, false).await;

    // An answer to another challenge is refused.
    let (_, stale) = assertion(&f, &mut key).await;
    let (other, _) = assertion(&f, &mut key).await;
    assert!(matches!(
        passkey_login(&f, &other, &stale, "203.0.113.5").await.expect("service"),
        PasskeyLoginServiceResult::AuthFailed
    ));
    f.expect_record("passkey", "passkey_rejected", "203.0.113.5", Some(&id), false).await;

    let (challenge_id, answer) = assertion(&f, &mut key).await;
    assert!(matches!(
        passkey_login(&f, &challenge_id, &answer, "203.0.113.6").await.expect("service"),
        PasskeyLoginServiceResult::Success(_)
    ));

    execute(&f.db, "UPDATE users SET verified = FALSE").await;
    let (challenge_id, answer) = assertion(&f, &mut key).await;
    passkey_login(&f, &challenge_id, &answer, "203.0.113.7").await.expect("service");
    f.expect_record("passkey", "unverified", "203.0.113.7", Some(&id), false).await;

    for _ in 0..10 {
        let _ = passkey_login(&f, "missing", LOGIN_ASSERTION_JSON, "203.0.113.8").await;
    }
    wait_for_count(&f.db, "SELECT COUNT(*) FROM auth_failures", 10).await;
    execute(&f.db, "DELETE FROM auth_failures").await;
    passkey_login(&f, "missing", LOGIN_ASSERTION_JSON, "203.0.113.8").await.expect("service");
    f.expect_record("passkey", "rate_limited", "203.0.113.8", None, false).await;
}
on_both_databases!(passkey_refusals);

async fn an_inactive_account_cannot_sign_in_with_a_passkey(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("key@example.com", true).await;
    let mut key = register_passkey(&f.db, &id).await;
    f.deactivate(&id).await;

    let (challenge_id, answer) = assertion(&f, &mut key).await;
    assert!(matches!(
        passkey_login(&f, &challenge_id, &answer, "203.0.113.1").await.expect("service"),
        PasskeyLoginServiceResult::InvalidCredentials
    ));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("passkey", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_sign_in_with_a_passkey);

async fn google_rate_limit_and_rejected_code(db: DbPool) {
    let mut f = Fixture::new(db);
    let attempt = |ip: &'static str, db: DbPool, kv: KVPool| async move {
        google_oauth_callback_service(GoogleOAuthCallbackParams {
            db: &db,
            kv: &kv,
            jwt_secret: SECRET,
            code: "not-a-real-code",
            state: None,
            ip,
            device: &device(ip),
            client_id: "client",
            client_secret: "secret",
            frontend_url: "http://localhost",
            encryption_key: &[0u8; 32],
            config: None,
        })
        .await
    };
    for _ in 0..10 {
        crate::rate_limiter::check_rate_limit(&f.kv, "203.0.113.1", "login")
            .await
            .expect("rate limit");
    }
    attempt("203.0.113.1", f.db.clone(), f.kv.clone())
        .await
        .expect("service");
    f.expect_record("google", "rate_limited", "203.0.113.1", None, false).await;

    // Google refuses the made-up code (or cannot be reached): either way the
    // exchange fails.
    assert!(attempt("203.0.113.2", f.db.clone(), f.kv.clone()).await.is_err());
    f.expect_record("google", "google_code_rejected", "203.0.113.2", None, false).await;
}
on_both_databases!(google_rate_limit_and_rejected_code);

async fn recovery_refusals(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.password_user("known@example.com", true).await;
    let unverified = f.user("new@example.com", false).await;

    recovery_verify_service(&f.db, &f.kv, "bad-token", &device("203.0.113.1"))
        .await
        .expect("service");
    f.expect_record("account_recovery", "invalid_link", "203.0.113.1", None, false).await;

    passkey_recovery_verify_service(
        &f.db,
        &f.kv,
        SECRET,
        &test_webauthn(),
        "bad-token",
        &device("203.0.113.2"),
    )
    .await
    .expect("service")
    .expect_err("refused");
    f.expect_record("passkey_recovery", "invalid_link", "203.0.113.2", None, false).await;

    let token = crate::token_service::create_verification_token_with_expiry(
        &f.db,
        "new@example.com",
        "account_recovery",
        Some(0.25),
    )
    .await
    .expect("token");
    recovery_verify_service(&f.db, &f.kv, &token, &device("203.0.113.3"))
        .await
        .expect("service");
    f.expect_record("account_recovery", "unverified", "203.0.113.3", Some(&unverified), false).await;

    recovery_set_password_service(&f.db, &f.kv, SECRET, "nope", PASSWORD, &device("203.0.113.4"))
        .await
        .expect("service");
    f.expect_record("account_recovery", "invalid_recovery_session", "203.0.113.4", None, false)
        .await;

    recovery_start_service(&f.db, &f.kv, &device("203.0.113.5"), "nobody@example.com")
        .await
        .expect("service");
    f.expect_record("account_recovery", "unknown_email", "203.0.113.5", None, true).await;

    recovery_start_service(&f.db, &f.kv, &device("203.0.113.6"), "new@example.com")
        .await
        .expect("service");
    f.expect_record("account_recovery", "unverified", "203.0.113.6", Some(&unverified), false).await;

    passkey_recovery_start_service(
        &f.db,
        &f.kv,
        &device("203.0.113.7"),
        "nobody@example.com",
        "http://localhost",
        false,
    )
    .await
    .expect("service");
    f.expect_record("passkey_recovery", "unknown_email", "203.0.113.7", None, true).await;

    for _ in 0..5 {
        let _ = crate::rate_limiter::check_rate_limit(&f.kv, "203.0.113.8", "register").await;
    }
    assert!(
        recovery_start_service(&f.db, &f.kv, &device("203.0.113.8"), "known@example.com")
            .await
            .is_err()
    );
    f.expect_record("account_recovery", "rate_limited", "203.0.113.8", Some(&id), false).await;

    for _ in 0..10 {
        let _ = crate::rate_limiter::check_rate_limit(&f.kv, "203.0.113.9", "passkey_recovery").await;
    }
    assert!(passkey_recovery_start_service(
        &f.db,
        &f.kv,
        &device("203.0.113.9"),
        "known@example.com",
        "http://localhost",
        false,
    )
    .await
    .is_err());
    f.expect_record("passkey_recovery", "rate_limited", "203.0.113.9", Some(&id), false).await;

    let complete = |cookie: Option<&'static str>, ip: &'static str, db: DbPool, kv: KVPool| async move {
        passkey_recovery_complete_service(PasskeyRecoveryCompleteParams {
            db: &db,
            kv: &kv,
            jwt_secret: SECRET,
            webauthn: &test_webauthn(),
            challenge_id: "missing",
            credential_json: REGISTER_CREDENTIAL_JSON,
            device: &device(ip),
            recovery_session_token: cookie,
        })
        .await
    };
    assert!(complete(None, "203.0.113.10", f.db.clone(), f.kv.clone()).await.is_err());
    f.expect_record("passkey_recovery", "invalid_recovery_session", "203.0.113.10", None, false)
        .await;
}
on_both_databases!(recovery_refusals);

async fn an_inactive_account_cannot_recover_into_a_session(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.password_user("gone@example.com", true).await;
    f.deactivate(&id).await;
    let session = crate::redis_ops::generate_token();
    crate::redis_ops::store_recovery_session(&f.kv, &session, &id)
        .await
        .expect("recovery session");

    let result = recovery_set_password_service(
        &f.db,
        &f.kv,
        SECRET,
        &session,
        "another-password",
        &device("203.0.113.1"),
    )
    .await
    .expect("service");
    assert!(matches!(result, RecoverySetPasswordServiceResult::InvalidCredentials));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("account_recovery", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_recover_into_a_session);

async fn an_inactive_account_cannot_sign_in_with_a_signup_link(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("gone@example.com", false).await;
    f.deactivate(&id).await;
    let token = crate::token_service::create_verification_token_with_expiry(
        &f.db,
        "gone@example.com",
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
        device: &device("203.0.113.1"),
        config: None,
        notice_route: &crate::notifications::AdminNoticeRoute::from_config(&config),
    })
    .await
    .expect("service");
    assert!(matches!(result, SignupVerifyServiceResult::Error { .. }));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("signup_link", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_sign_in_with_a_signup_link);

/// A failure to record is logged and does not change what the caller sees.
async fn recording_failure_never_blocks_a_login(db: DbPool) {
    let f = Fixture::new(db);
    f.password_user("known@example.com", true).await;
    execute(&f.db, "DROP TABLE auth_failures").await;
    let logs = capture_tracing();

    assert!(matches!(
        f.login("known@example.com", WRONG_PASSWORD, None, "203.0.113.1").await,
        LoginServiceResult::InvalidCredentials
    ));
    for _ in 0..500 {
        if logs.has_error_containing("Failed to record a failed login") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the failure to record was not logged: {:?}", logs.events());
}
on_both_databases!(recording_failure_never_blocks_a_login);

async fn an_inactive_account_cannot_sign_in_with_google(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("gone@example.com", true).await;
    f.deactivate(&id).await;

    let result = complete_google_sign_in(GoogleSignIn {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        device: &device("203.0.113.1"),
        frontend_url: "http://localhost",
        encryption_key: &[0u8; 32],
        config: None,
        user_info: serde_json::from_value(serde_json::json!({
            "id": "google-id",
            "email": "gone@example.com",
        }))
        .expect("user info"),
        oauth_continue: None,
    })
    .await
    .expect("service");
    assert!(matches!(result, GoogleOAuthServiceResult::InvalidCredentials));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("google", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_sign_in_with_google);

async fn an_inactive_account_cannot_sign_in_by_accepting_terms(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("gone@example.com", true).await;
    f.deactivate(&id).await;
    let token = crate::redis_ops::generate_token();
    crate::redis_ops::store_pending_terms(
        &f.kv,
        &token,
        &serde_json::json!({ "user_id": id, "email": "gone@example.com" }),
    )
    .await
    .expect("pending terms");

    let outcome = crate::onboarding_service::accept_terms(
        &f.db,
        &f.kv,
        &[0u8; 32],
        &kyomi_core::Config::test_config(),
        &device("203.0.113.1"),
        &token,
        false,
    )
    .await
    .expect("service");
    assert!(matches!(
        outcome,
        crate::onboarding_service::AcceptTermsOutcome::InvalidCredentials
    ));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("google", "inactive_account", "203.0.113.1", Some(&id), false).await;
}
on_both_databases!(an_inactive_account_cannot_sign_in_by_accepting_terms);

async fn an_inactive_account_cannot_recover_a_passkey_into_a_session(db: DbPool) {
    let mut f = Fixture::new(db);
    let id = f.user("gone@example.com", true).await;
    let token = crate::token_service::create_verification_token_with_expiry(
        &f.db,
        "gone@example.com",
        "passkey_recovery",
        Some(0.25),
    )
    .await
    .expect("token");
    let started = passkey_recovery_verify_service(
        &f.db,
        &f.kv,
        SECRET,
        &test_webauthn(),
        &token,
        &device("203.0.113.1"),
    )
    .await
    .expect("service")
    .expect("accepted");
    f.deactivate(&id).await;

    let result = passkey_recovery_complete_service(PasskeyRecoveryCompleteParams {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        webauthn: &test_webauthn(),
        challenge_id: &started.challenge_id,
        credential_json: REGISTER_CREDENTIAL_JSON,
        device: &device("203.0.113.2"),
        recovery_session_token: Some(&started.recovery_session_jwt),
    })
    .await;
    assert!(result.is_err());
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM refresh_tokens").await, 0);
    f.expect_record("passkey_recovery", "inactive_account", "203.0.113.2", Some(&id), false)
        .await;
}
on_both_databases!(an_inactive_account_cannot_recover_a_passkey_into_a_session);

async fn a_made_up_signup_link_is_recorded(db: DbPool) {
    let mut f = Fixture::new(db);
    let config = kyomi_core::Config::test_config();
    let result = signup_verify_service(SignupVerifyParams {
        db: &f.db,
        kv: &f.kv,
        jwt_secret: SECRET,
        token: "not-a-token",
        name: None,
        terms_accepted: true,
        marketing_consent: false,
        device: &device("203.0.113.1"),
        config: None,
        notice_route: &crate::notifications::AdminNoticeRoute::from_config(&config),
    })
    .await
    .expect("service");
    assert!(matches!(result, SignupVerifyServiceResult::InvalidToken));
    f.expect_record("signup_link", "invalid_link", "203.0.113.1", None, false).await;
}
on_both_databases!(a_made_up_signup_link_is_recorded);

async fn a_made_up_terms_token_is_recorded(db: DbPool) {
    let mut f = Fixture::new(db);
    let outcome = crate::onboarding_service::accept_terms(
        &f.db,
        &f.kv,
        &[0u8; 32],
        &kyomi_core::Config::test_config(),
        &device("203.0.113.1"),
        "not-a-token",
        false,
    )
    .await
    .expect("service");
    assert!(matches!(
        outcome,
        crate::onboarding_service::AcceptTermsOutcome::InvalidToken
    ));
    f.expect_record("google", "invalid_challenge", "203.0.113.1", None, false).await;
}
on_both_databases!(a_made_up_terms_token_is_recorded);
