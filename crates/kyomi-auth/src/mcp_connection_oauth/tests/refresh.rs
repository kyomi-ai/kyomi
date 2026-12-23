// SPDX-License-Identifier: AGPL-3.0-or-later
//! Token renewal. Every race is ordered by gates in the injected transport and
//! by the authorizer's signal that a caller is waiting, never by time.
use super::*;
use crate::mcp_connection_service::tests::save_during_change;
use crate::mcp_connection_service::{
    clear_own_token, delete_connection, set_shared_token, update_connection,
};
use futures_util::future::join_all;
use kyomi_mcp_client::{DispatchCertainty, ErrorKind};
use kyomi_types::mcp_connection::McpConnectionUpdate;
use std::collections::HashMap;
use tokio::sync::Semaphore;

const TOKEN_ENDPOINT: &str = "https://accounts.example.com/token";
const CLIENT_SECRET: &str = "test-client-secret";

/// Wait for a signal that orders a race. The limit only turns a signal that
/// can never come into a failure.
async fn take(signal: &Semaphore, permits: u32, what: &str) {
    tokio::time::timeout(Duration::from_secs(60), signal.acquire_many(permits))
        .await
        .unwrap_or_else(|_| panic!("never saw {what}"))
        .unwrap()
        .forget();
}

/// How the fake token endpoint answers a refresh.
#[derive(Clone, Copy)]
enum Answer {
    /// New tokens `access-N` and, if `rotate`, `refresh-N`.
    Tokens {
        expires_in: Option<i64>,
        rotate: bool,
        scope: Option<&'static str>,
    },
    Refusal(u16, &'static str),
    Broken,
}
const FRESH: Answer = Answer::Tokens {
    expires_in: Some(3600),
    rotate: true,
    scope: Some("read"),
};
const INVALID_GRANT: Answer = Answer::Refusal(400, "invalid_grant");

struct Sent {
    url: String,
    authorization: Option<String>,
    form: HashMap<String, String>,
}

struct Endpoint {
    sent: Mutex<Vec<Sent>>,
    answer: Mutex<Answer>,
    held: AtomicBool,
    /// One permit for each request that arrived while held.
    entered: Semaphore,
    release: Semaphore,
}
impl Endpoint {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::default(),
            answer: Mutex::new(answer),
            held: AtomicBool::new(false),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        })
    }
    fn held(answer: Answer) -> Arc<Self> {
        let endpoint = Self::new(answer);
        endpoint.held.store(true, Ordering::SeqCst);
        endpoint
    }
    fn set(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }
    fn calls(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    async fn arrived(&self) {
        take(&self.entered, 1, "a provider request").await;
    }
    fn answer_one(&self) {
        self.release.add_permits(1);
    }
}

#[async_trait::async_trait]
impl HttpTransport for Endpoint {
    async fn execute(
        &self,
        request: HttpRequest,
    ) -> std::result::Result<HttpResponse, kyomi_mcp_client::Error> {
        assert_eq!(request.method, reqwest::Method::POST);
        let number = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(Sent {
                url: request.url,
                authorization: request.authorization,
                form: url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect(),
            });
            sent.len()
        };
        if self.held.load(Ordering::SeqCst) {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        let answer = *self.answer.lock().unwrap();
        match answer {
            Answer::Broken => Err(kyomi_mcp_client::Error::new(
                ErrorKind::Transport,
                DispatchCertainty::MayHaveBeenSent,
            )),
            Answer::Refusal(status, error) => Ok(response(
                status,
                serde_json::json!({"error": error, "error_description": "remote secret"}),
            )),
            Answer::Tokens {
                expires_in,
                rotate,
                scope,
            } => {
                let mut body = serde_json::json!({
                    "access_token": format!("access-{number}"),
                    "token_type": "Bearer",
                });
                if rotate {
                    body["refresh_token"] = format!("refresh-{number}").into();
                }
                if let Some(seconds) = expires_in {
                    body["expires_in"] = seconds.into();
                }
                if let Some(scope) = scope {
                    body["scope"] = scope.into();
                }
                Ok(response(200, body))
            }
        }
    }
}

fn credential(expires_in: Option<i64>) -> Credential {
    Credential {
        access_token: "access-0".into(),
        refresh_token: Some("refresh-0".into()),
        issuer: ISSUER.into(),
        resource: RESOURCE.into(),
        token_endpoint: TOKEN_ENDPOINT.into(),
        client_id: "kyomi".into(),
        client_secret: None,
        auth_method: "none".into(),
        scopes: vec!["read".into()],
        expires_at: expires_in.map(|seconds| chrono::Utc::now().timestamp() + seconds),
    }
}

fn owner(connection: &McpConnection, user: &AuthUser) -> Option<String> {
    (connection.credential_mode == McpCredentialMode::Private).then(|| user.user_id.clone())
}

/// Write `credential` as `user`'s row (the shared row on a shared connection),
/// as a completed sign-in leaves it.
async fn seed(f: &Fixture, connection: &McpConnection, user: &AuthUser, credential: &Credential) {
    let id = &connection.connection_id;
    let user_id = owner(connection, user);
    let encrypted =
        crate::encryption::encrypt(&serde_json::to_string(credential).unwrap(), &KEY).unwrap();
    db_execute!(
        f.db,
        "DELETE FROM mcp_connection_credentials WHERE connection_id = $1 AND COALESCE(user_id, '') = $2",
        id,
        user_id.clone().unwrap_or_default()
    )
    .unwrap();
    db_execute!(
        f.db,
        "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret) VALUES ($1, $2, $3)",
        id,
        user_id,
        encrypted
    )
    .unwrap();
}

/// A shared OAuth connection whose stored token has `expires_in` seconds left.
async fn signed_in(f: &Fixture, name: &str, expires_in: i64) -> McpConnection {
    let connection = oauth(f, name, McpCredentialMode::Shared).await;
    seed(f, &connection, &f.admin, &credential(Some(expires_in))).await;
    connection
}

#[derive(sqlx::FromRow)]
struct State {
    encrypted_secret: String,
    needs_sign_in: bool,
    refresh_claim: Option<String>,
    refresh_claim_expires_at: Option<i64>,
}
async fn state(f: &Fixture, connection: &McpConnection) -> State {
    db_fetch_optional!(
        f.db,
        State,
        "SELECT encrypted_secret, needs_sign_in, refresh_claim, refresh_claim_expires_at FROM mcp_connection_credentials WHERE connection_id = $1",
        &connection.connection_id
    )
    .unwrap()
    .expect("a stored credential")
}
fn opened(state: &State) -> Credential {
    serde_json::from_str(&crate::encryption::decrypt(&state.encrypted_secret, &KEY).unwrap())
        .unwrap()
}

/// What a claim left by another server looks like.
async fn claim(f: &Fixture, connection: &McpConnection, seconds_left: i64) {
    db_execute!(
        f.db,
        "UPDATE mcp_connection_credentials SET refresh_claim = 'other-server', refresh_claim_expires_at = $1 WHERE connection_id = $2",
        chrono::Utc::now().timestamp() + seconds_left,
        &connection.connection_id
    )
    .unwrap();
}
/// Let the live claim run out, as it does when its server stops.
async fn lapse(f: &Fixture, connection: &McpConnection) {
    db_execute!(
        f.db,
        "UPDATE mcp_connection_credentials SET refresh_claim_expires_at = $1 WHERE connection_id = $2",
        chrono::Utc::now().timestamp() - 1,
        &connection.connection_id
    )
    .unwrap();
}

async fn call(
    authorizer: &McpAuthorizer,
    f: &Fixture,
    user: &AuthUser,
    connection: &McpConnection,
) -> std::result::Result<String, McpAuthorizationError> {
    authorizer
        .authorization(
            &f.db,
            &f.ws,
            &user.user_id,
            &connection.connection_id,
            &KEY,
        )
        .await
        .map(|a| a.header.expect("an authorization header"))
}
async fn waiting(authorizer: &McpAuthorizer, callers: u32) {
    take(&authorizer.waiting, callers, "a waiting caller").await;
}
fn message(result: std::result::Result<String, McpAuthorizationError>) -> String {
    match result {
        Err(
            error @ (McpAuthorizationError::SignInRejected
            | McpAuthorizationError::RenewalRefused
            | McpAuthorizationError::RenewalUnreachable),
        ) => error.to_string(),
        other => panic!("expected a sign-in error, got {other:?}"),
    }
}

/// A real sign-in, past its expiry: the next use renews it and stores the new
/// tokens, with no one signing in again.
async fn an_expired_token_is_renewed_on_use(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let sign_in = service(provider.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let started = start(&sign_in, &f, &f.admin, &connection).await;
    sign_in
        .callback(&f.db, &f.admin, callback(&started), &KEY)
        .await
        .unwrap();
    let mut stored = stored_credential(&f, &f.admin, &connection).await.unwrap();
    stored.expires_at = Some(chrono::Utc::now().timestamp() - 5);
    seed(&f, &connection, &f.admin, &stored).await;

    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let authorization = authorizer
        .authorization(&f.db, &f.ws, &f.a.user_id, &connection.connection_id, &KEY)
        .await
        .unwrap();
    assert_eq!(authorization.header.as_deref(), Some("Bearer access-1"));
    assert_eq!(authorization.endpoint, RESOURCE);
    let row = state(&f, &connection).await;
    let renewed = opened(&row);
    assert_eq!(renewed.access_token, "access-1");
    assert_eq!(renewed.refresh_token.as_deref(), Some("refresh-1"));
    let left = renewed.expires_at.unwrap() - chrono::Utc::now().timestamp();
    assert!((3590..=3600).contains(&left), "{left}");
    assert_eq!(renewed.token_endpoint, stored.token_endpoint);
    assert!(!row.needs_sign_in);
    assert_eq!(row.refresh_claim, None);
    assert_eq!(row.refresh_claim_expires_at, None);
    {
        let sent = endpoint.sent.lock().unwrap();
        assert_eq!(sent[0].url, TOKEN_ENDPOINT);
        assert_eq!(sent[0].authorization, None);
        let expected = [
            ("grant_type", "refresh_token"),
            ("refresh_token", "test-remote-refresh-token"),
            ("resource", RESOURCE),
            ("client_id", "test-dcr-client"),
        ];
        assert_eq!(
            sent[0].form,
            expected
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into()
        );
    }
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-1"
    );
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(an_expired_token_is_renewed_on_use);

/// The client authenticates as it did when signing in.
async fn confidential_clients_authenticate_the_refresh(f: Fixture) {
    for method in ["client_secret_post", "client_secret_basic"] {
        let connection = oauth(&f, method, McpCredentialMode::Shared).await;
        let mut stored = credential(Some(0));
        stored.auth_method = method.into();
        stored.client_secret = Some(CLIENT_SECRET.into());
        seed(&f, &connection, &f.admin, &stored).await;
        let endpoint = Endpoint::new(FRESH);
        call(
            &McpAuthorizer::new(endpoint.clone()),
            &f,
            &f.admin,
            &connection,
        )
        .await
        .unwrap();
        let sent = endpoint.sent.lock().unwrap();
        if method == "client_secret_post" {
            assert_eq!(sent[0].authorization, None);
            assert_eq!(sent[0].form["client_id"], "kyomi");
            assert_eq!(sent[0].form["client_secret"], CLIENT_SECRET);
        } else {
            use base64::engine::general_purpose::STANDARD;
            let expected = format!(
                "Basic {}",
                STANDARD.encode(format!("kyomi:{CLIENT_SECRET}"))
            );
            assert_eq!(sent[0].authorization.as_deref(), Some(expected.as_str()));
            assert!(!sent[0].form.contains_key("client_secret"));
        }
    }
    f.cleanup().await;
}
on_both_databases!(confidential_clients_authenticate_the_refresh);

async fn a_response_keeps_what_it_does_not_replace(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::new(Answer::Tokens {
        expires_in: None,
        rotate: false,
        scope: None,
    });
    let authorizer = McpAuthorizer::new(endpoint.clone());
    for _ in 0..2 {
        assert_eq!(
            call(&authorizer, &f, &f.admin, &connection).await.unwrap(),
            "Bearer access-1"
        );
    }
    let renewed = opened(&state(&f, &connection).await);
    assert_eq!(renewed.refresh_token.as_deref(), Some("refresh-0"));
    assert_eq!(renewed.scopes, vec!["read".to_string()]);
    assert_eq!(renewed.expires_at, None);
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(a_response_keeps_what_it_does_not_replace);

/// A dashboard's charts all loading at once.
async fn twelve_uses(f: Fixture, expires_in: i64) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::held(Answer::Tokens {
        expires_in: Some(expires_in),
        rotate: true,
        scope: Some("read"),
    });
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let uses = join_all((0..12).map(|_| call(&authorizer, &f, &f.a, &connection)));
    let provider = async {
        endpoint.arrived().await;
        waiting(&authorizer, 11).await;
        // A second request would be held too: answer as many as could come.
        endpoint.release.add_permits(12);
    };
    let (results, ()) = tokio::join!(uses, provider);
    for result in results {
        assert_eq!(result.unwrap(), "Bearer access-1");
    }
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
async fn twelve_concurrent_uses_make_one_refresh(f: Fixture) {
    twelve_uses(f, 3600).await;
}
on_both_databases!(twelve_concurrent_uses_make_one_refresh);

/// A token shorter lived than the renewal margin must not make the callers who
/// waited for it refresh one after another.
async fn twelve_uses_of_a_short_lived_token_make_one_refresh(f: Fixture) {
    twelve_uses(f, 30).await;
}
on_both_databases!(twelve_uses_of_a_short_lived_token_make_one_refresh);

async fn two_replicas_make_one_refresh(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::held(FRESH);
    let first = McpAuthorizer::new(endpoint.clone());
    let second = McpAuthorizer::new(endpoint.clone());
    let other_pool = f.second_pool().await;
    let on_first = call(&first, &f, &f.a, &connection);
    let on_second = async {
        endpoint.arrived().await;
        let authorization = second.authorization(
            &other_pool,
            &f.ws,
            &f.b.user_id,
            &connection.connection_id,
            &KEY,
        );
        let release = async {
            waiting(&second, 1).await;
            endpoint.release.add_permits(2);
        };
        tokio::join!(authorization, release).0.unwrap().header
    };
    let (a, b) = tokio::join!(on_first, on_second);
    assert_eq!(a.unwrap(), "Bearer access-1");
    assert_eq!(b.as_deref(), Some("Bearer access-1"));
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(two_replicas_make_one_refresh);

async fn a_stopped_servers_claim_is_taken_over(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    claim(&f, &connection, 60).await;
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let use_ = call(&authorizer, &f, &f.a, &connection);
    let server_stops = async {
        waiting(&authorizer, 1).await;
        assert_eq!(endpoint.calls(), 0, "a live claim is waited on");
        lapse(&f, &connection).await;
    };
    let (result, ()) = tokio::join!(use_, server_stops);
    assert_eq!(result.unwrap(), "Bearer access-1");
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(a_stopped_servers_claim_is_taken_over);

/// The stopped server's request had already replaced the refresh token.
async fn a_rotated_token_lost_with_its_server_asks_for_sign_in(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    claim(&f, &connection, -1).await;
    let endpoint = Endpoint::new(INVALID_GRANT);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let text = message(call(&authorizer, &f, &f.a, &connection).await);
    assert!(text.contains("sign in again"), "{text}");
    assert!(state(&f, &connection).await.needs_sign_in);
    f.cleanup().await;
}
on_both_databases!(a_rotated_token_lost_with_its_server_asks_for_sign_in);

async fn a_caller_that_goes_away_does_not_lose_the_new_token(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::held(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    {
        let abandoned = call(&authorizer, &f, &f.a, &connection);
        tokio::pin!(abandoned);
        tokio::select! {
            _ = &mut abandoned => panic!("answered before the provider did"),
            _ = endpoint.arrived() => {}
        }
    }
    let next = call(&authorizer, &f, &f.b, &connection);
    let provider = async {
        waiting(&authorizer, 1).await;
        endpoint.answer_one();
    };
    let (result, ()) = tokio::join!(next, provider);
    assert_eq!(result.unwrap(), "Bearer access-1");
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(a_caller_that_goes_away_does_not_lose_the_new_token);

/// A new sign-in completes while the old token's refresh is at the provider.
/// Its late answer, success or refusal, changes nothing.
async fn a_late_answer_leaves_a_newer_credential_alone(f: Fixture) {
    for (number, answer) in [FRESH, INVALID_GRANT].into_iter().enumerate() {
        let connection = signed_in(&f, &format!("late {number}"), 0).await;
        let endpoint = Endpoint::held(answer);
        let authorizer = McpAuthorizer::new(endpoint.clone());
        let mut newer = credential(Some(3600));
        newer.access_token = "signed-in-again".into();
        let use_ = call(&authorizer, &f, &f.a, &connection);
        let sign_in = async {
            endpoint.arrived().await;
            seed(&f, &connection, &f.admin, &newer).await;
            endpoint.answer_one();
        };
        let (result, ()) = tokio::join!(use_, sign_in);
        assert_eq!(result.unwrap(), "Bearer signed-in-again");
        let row = state(&f, &connection).await;
        assert_eq!(opened(&row).access_token, "signed-in-again");
        assert!(!row.needs_sign_in);
        assert_eq!(endpoint.calls(), 1);
    }
    f.cleanup().await;
}
on_both_databases!(a_late_answer_leaves_a_newer_credential_alone);

/// A refresh outlives its claim, a second one is refused because the first
/// already replaced the token, and then the first answers: its tokens win.
async fn a_stalled_refresh_still_stores_its_tokens(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let slow = Endpoint::held(FRESH);
    let first = McpAuthorizer::new(slow.clone());
    let refused = Endpoint::new(INVALID_GRANT);
    let second = McpAuthorizer::new(refused.clone());
    let use_ = call(&first, &f, &f.a, &connection);
    let overtaken = async {
        slow.arrived().await;
        lapse(&f, &connection).await;
        message(call(&second, &f, &f.b, &connection).await);
        assert!(state(&f, &connection).await.needs_sign_in);
        slow.answer_one();
    };
    let (result, ()) = tokio::join!(use_, overtaken);
    assert_eq!(result.unwrap(), "Bearer access-1");
    let row = state(&f, &connection).await;
    assert!(!row.needs_sign_in);
    assert_eq!(opened(&row).access_token, "access-1");
    assert_eq!((slow.calls(), refused.calls()), (1, 1));
    f.cleanup().await;
}
on_both_databases!(a_stalled_refresh_still_stores_its_tokens);

/// An older claimant's refusal arrives while a newer one is at the provider.
async fn a_late_refusal_cannot_mark_a_credential_being_refreshed(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let old = Endpoint::held(INVALID_GRANT);
    let first = McpAuthorizer::new(old.clone());
    let new = Endpoint::held(FRESH);
    let second = McpAuthorizer::new(new.clone());
    let older = call(&first, &f, &f.a, &connection);
    let newer = async {
        old.arrived().await;
        lapse(&f, &connection).await;
        let use_ = call(&second, &f, &f.b, &connection);
        let order = async {
            new.arrived().await;
            old.answer_one();
            // The older caller is refused, finds the newer claim and waits.
            waiting(&first, 1).await;
            assert!(!state(&f, &connection).await.needs_sign_in);
            new.answer_one();
        };
        tokio::join!(use_, order).0
    };
    let (older, newer) = tokio::join!(older, newer);
    assert_eq!(older.unwrap(), "Bearer access-1");
    assert_eq!(newer.unwrap(), "Bearer access-1");
    assert!(!state(&f, &connection).await.needs_sign_in);
    assert_eq!((old.calls(), new.calls()), (1, 1));
    f.cleanup().await;
}
on_both_databases!(a_late_refusal_cannot_mark_a_credential_being_refreshed);

async fn a_rejected_refresh_token_marks_the_credential(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let before = state(&f, &connection).await;
    let endpoint = Endpoint::new(INVALID_GRANT);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    for user in [&f.a, &f.b] {
        let text = message(call(&authorizer, &f, user, &connection).await);
        assert!(text.contains("sign in again"), "{text}");
    }
    let after = state(&f, &connection).await;
    assert!(after.needs_sign_in);
    assert_eq!(after.encrypted_secret, before.encrypted_secret);
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(a_rejected_refresh_token_marks_the_credential);

/// Every other failure leaves the credential as it was, is shared by the
/// callers who waited on it, and is tried again by a later one.
async fn other_failures_leave_the_credential_intact(f: Fixture) {
    let unreachable = "did not answer";
    let refusal = "signing in again may fix it";
    let cases = [
        (Answer::Broken, unreachable),
        (Answer::Refusal(500, "server_error"), unreachable),
        (Answer::Refusal(429, "slow_down"), unreachable),
        (Answer::Refusal(408, "timeout"), unreachable),
        (Answer::Refusal(401, "invalid_client"), refusal),
        (Answer::Refusal(400, "invalid_request"), refusal),
        (
            Answer::Tokens {
                expires_in: Some(3600),
                rotate: true,
                scope: Some("read write"),
            },
            refusal,
        ),
        (
            Answer::Tokens {
                expires_in: Some(-1),
                rotate: true,
                scope: None,
            },
            refusal,
        ),
    ];
    for (number, (answer, expected)) in cases.into_iter().enumerate() {
        let connection = signed_in(&f, &format!("failing {number}"), 0).await;
        let before = state(&f, &connection).await;
        let endpoint = Endpoint::held(answer);
        let authorizer = McpAuthorizer::new(endpoint.clone());
        let uses = join_all((0..3).map(|_| call(&authorizer, &f, &f.a, &connection)));
        let provider = async {
            endpoint.arrived().await;
            waiting(&authorizer, 2).await;
            endpoint.release.add_permits(3);
        };
        let (results, ()) = tokio::join!(uses, provider);
        for result in results {
            let text = message(result);
            assert!(text.contains(expected), "{number}: {text}");
            assert!(!text.contains("remote secret"), "{text}");
        }
        let after = state(&f, &connection).await;
        assert!(!after.needs_sign_in, "{number}");
        assert_eq!(after.encrypted_secret, before.encrypted_secret);
        assert_eq!(endpoint.calls(), 1, "{number}");

        endpoint.held.store(false, Ordering::SeqCst);
        endpoint.set(FRESH);
        assert_eq!(
            call(&authorizer, &f, &f.a, &connection).await.unwrap(),
            "Bearer access-2"
        );
    }
    f.cleanup().await;
}
on_both_databases!(other_failures_leave_the_credential_intact);

async fn a_database_failure_leaves_the_credential_intact(f: Fixture) {
    for (number, answer) in [FRESH, INVALID_GRANT, Answer::Broken]
        .into_iter()
        .enumerate()
    {
        let connection = signed_in(&f, &format!("failing {number}"), 0).await;
        let before = state(&f, &connection).await;
        let endpoint = Endpoint::held(answer);
        let authorizer = McpAuthorizer::new(endpoint.clone());
        let failing = f.second_pool().await;
        let use_ = authorizer.authorization(
            &failing,
            &f.ws,
            &f.a.user_id,
            &connection.connection_id,
            &KEY,
        );
        let outage = async {
            endpoint.arrived().await;
            match &failing {
                DbPool::Sqlite(pool) => pool.close().await,
                DbPool::Postgres(pool) => pool.close().await,
            }
            endpoint.answer_one();
        };
        let (result, ()) = tokio::join!(use_, outage);
        assert!(matches!(result, Err(McpAuthorizationError::Internal(Error::Sqlx(_)))), "{number}");
        let after = state(&f, &connection).await;
        assert!(!after.needs_sign_in);
        assert_eq!(after.encrypted_secret, before.encrypted_secret);
    }
    f.cleanup().await;
}
on_both_databases!(a_database_failure_leaves_the_credential_intact);

async fn only_a_token_about_to_expire_is_renewed(f: Fixture) {
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let later = signed_in(&f, "later", 180).await;
    assert_eq!(
        call(&authorizer, &f, &f.a, &later).await.unwrap(),
        "Bearer access-0"
    );
    assert_eq!(endpoint.calls(), 0);
    // Not enough for the four 30 s operations of one call.
    let soon = signed_in(&f, "soon", 100).await;
    assert_eq!(
        call(&authorizer, &f, &f.a, &soon).await.unwrap(),
        "Bearer access-1"
    );
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(only_a_token_about_to_expire_is_renewed);

/// Inside the renewal margin the stored token still works.
async fn a_token_that_still_works_is_used_when_it_cannot_be_renewed(f: Fixture) {
    let connection = signed_in(&f, "Shared", 30).await;
    let endpoint = Endpoint::new(Answer::Broken);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    // Another server is refreshing: no waiting, no second request.
    claim(&f, &connection, 60).await;
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-0"
    );
    assert_eq!(endpoint.calls(), 0);
    lapse(&f, &connection).await;
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-0"
    );
    assert_eq!(endpoint.calls(), 1);
    assert!(!state(&f, &connection).await.needs_sign_in);
    endpoint.set(INVALID_GRANT);
    let text = message(call(&authorizer, &f, &f.a, &connection).await);
    assert!(text.contains("sign in again"), "{text}");
    assert!(state(&f, &connection).await.needs_sign_in);
    f.cleanup().await;
}
on_both_databases!(a_token_that_still_works_is_used_when_it_cannot_be_renewed);

/// The stored token runs out while an early renewal is at the provider: the
/// failure is the renewal's, not a plain expiry.
async fn a_token_that_expires_during_a_failed_renewal_reports_the_failure(f: Fixture) {
    let connection = signed_in(&f, "Shared", 2).await;
    let expires_at = opened(&state(&f, &connection).await).expires_at.unwrap();
    let endpoint = Endpoint::held(Answer::Broken);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let use_ = call(&authorizer, &f, &f.a, &connection);
    let slow_provider = async {
        endpoint.arrived().await;
        // Expiry is read from the clock, so only the clock can pass it.
        while chrono::Utc::now().timestamp() < expires_at {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        endpoint.answer_one();
    };
    let (result, ()) = tokio::join!(use_, slow_provider);
    let text = message(result);
    assert!(text.contains("did not answer"), "{text}");
    f.cleanup().await;
}
on_both_databases!(a_token_that_expires_during_a_failed_renewal_reports_the_failure);

async fn a_credential_without_a_refresh_token_reports_expiry(f: Fixture) {
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let mut stored = credential(Some(30));
    stored.refresh_token = None;
    seed(&f, &connection, &f.admin, &stored).await;
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-0"
    );
    stored.expires_at = Some(chrono::Utc::now().timestamp() - 1);
    seed(&f, &connection, &f.admin, &stored).await;
    assert_eq!(
        message(call(&authorizer, &f, &f.a, &connection).await),
        "The MCP sign-in is no longer accepted; sign in again"
    );
    assert!(!state(&f, &connection).await.needs_sign_in);
    assert_eq!(endpoint.calls(), 0);
    f.cleanup().await;
}
on_both_databases!(a_credential_without_a_refresh_token_reports_expiry);

/// A response naming fewer scopes does not shrink what was consented to.
async fn a_narrower_answer_keeps_the_consented_scopes(f: Fixture) {
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let mut stored = credential(Some(0));
    stored.scopes = vec!["read".into(), "write".into()];
    seed(&f, &connection, &f.admin, &stored).await;
    // Short lived, so the next use renews again.
    let answer = |scope| Answer::Tokens {
        expires_in: Some(1),
        rotate: true,
        scope: Some(scope),
    };
    let endpoint = Endpoint::new(answer("read"));
    let authorizer = McpAuthorizer::new(endpoint.clone());
    call(&authorizer, &f, &f.a, &connection).await.unwrap();
    assert_eq!(opened(&state(&f, &connection).await).scopes, stored.scopes);
    endpoint.set(answer("read write"));
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-2"
    );
    f.cleanup().await;
}
on_both_databases!(a_narrower_answer_keeps_the_consented_scopes);

fn gated(endpoint: &Arc<Endpoint>) -> (McpAuthorizer, Arc<super::super::refresh::Gate>) {
    let gate = Arc::new(super::super::refresh::Gate {
        reached: Semaphore::new(0),
        open: Semaphore::new(0),
    });
    let mut authorizer = McpAuthorizer::new(endpoint.clone());
    authorizer.before_claim = Some(gate.clone());
    (authorizer, gate)
}

/// A caller reads the row, and another's refresh runs and fails before it
/// claims: it takes that failure and asks the provider nothing.
async fn a_refresh_that_failed_in_between_is_not_repeated(f: Fixture) {
    for (number, expires_in) in [0, 30].into_iter().enumerate() {
        let connection = signed_in(&f, &format!("between {number}"), expires_in).await;
        let endpoint = Endpoint::new(Answer::Broken);
        let (late, gate) = gated(&endpoint);
        let first = McpAuthorizer::new(endpoint.clone());
        let late_use = call(&late, &f, &f.a, &connection);
        let in_between = async {
            take(&gate.reached, 1, "the late caller").await;
            let result = call(&first, &f, &f.b, &connection).await;
            gate.open.add_permits(2);
            result
        };
        let (late_result, first_result) = tokio::join!(late_use, in_between);
        if expires_in == 0 {
            assert!(message(late_result).contains("did not answer"));
            assert!(message(first_result).contains("did not answer"));
        } else {
            assert_eq!(late_result.unwrap(), "Bearer access-0");
            assert_eq!(first_result.unwrap(), "Bearer access-0");
        }
        assert_eq!(endpoint.calls(), 1, "{expires_in}");
    }
    f.cleanup().await;
}
on_both_databases!(a_refresh_that_failed_in_between_is_not_repeated);

/// Nothing is left claimed and unworked when a caller goes before the claim.
async fn a_caller_gone_before_the_claim_still_renews(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::held(FRESH);
    let (authorizer, gate) = gated(&endpoint);
    {
        let abandoned = call(&authorizer, &f, &f.a, &connection);
        tokio::pin!(abandoned);
        tokio::select! {
            _ = &mut abandoned => panic!("answered before the claim"),
            _ = take(&gate.reached, 1, "the claim") => {}
        }
    }
    gate.open.add_permits(1);
    endpoint.arrived().await;
    endpoint.answer_one();
    assert_eq!(
        call(
            &McpAuthorizer::new(endpoint.clone()),
            &f,
            &f.b,
            &connection
        )
        .await
        .unwrap(),
        "Bearer access-1"
    );
    assert_eq!(endpoint.calls(), 1);
    f.cleanup().await;
}
on_both_databases!(a_caller_gone_before_the_claim_still_renews);

/// The caller has gone and the new token cannot be saved: the loss is logged.
async fn a_token_lost_after_its_caller_left_is_logged(f: Fixture) {
    let logs = kyomi_test_tracing::capture_tracing();
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::held(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let failing = f.second_pool().await;
    {
        let abandoned = authorizer.authorization(
            &failing,
            &f.ws,
            &f.a.user_id,
            &connection.connection_id,
            &KEY,
        );
        tokio::pin!(abandoned);
        tokio::select! {
            _ = &mut abandoned => panic!("answered before the provider did"),
            _ = endpoint.arrived() => {}
        }
    }
    match &failing {
        DbPool::Sqlite(pool) => pool.close().await,
        DbPool::Postgres(pool) => pool.close().await,
    }
    endpoint.answer_one();
    let logged = async {
        while !logs.has_message_containing(tracing::Level::WARN, "could not be recorded") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), logged)
        .await
        .expect("a warning for the lost token");
    let events: String = logs.events().into_iter().map(|(_, m)| m + "\n").collect();
    assert!(events.contains(&connection.connection_id), "{events}");
    for secret in ["access-", "refresh-"] {
        assert!(!events.contains(secret), "{events}");
    }
    f.cleanup().await;
}
on_both_databases!(a_token_lost_after_its_caller_left_is_logged);

/// Holds every lookup, so requests through the real client pile up.
struct StalledDns(Semaphore);
#[async_trait::async_trait]
impl kyomi_mcp_client::Resolver for StalledDns {
    async fn resolve(
        &self,
        _host: &str,
        _port: u16,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, kyomi_mcp_client::Error> {
        self.0.add_permits(1);
        std::future::pending().await
    }
}

/// Many credentials due at once all reach the provider.
#[tokio::test]
async fn the_production_transport_has_no_cap_on_concurrent_requests() {
    let dns = Arc::new(StalledDns(Semaphore::new(0)));
    let client = SafeHttpClient::with_resolver(
        kyomi_mcp_client::Limits::default(),
        crate::mcp_connection_service::transport_policy(Deployment::KyomiCloud),
        dns.clone(),
    )
    .unwrap();
    let requests = join_all((0..50).map(|_| {
        client.execute(HttpRequest {
            method: reqwest::Method::POST,
            url: TOKEN_ENDPOINT.into(),
            authorization: None,
            content_type: None,
            body: vec![],
            mcp_headers: vec![],
        })
    }));
    tokio::select! {
        results = requests => panic!("{} requests ended early", results.len()),
        _ = take(&dns.0, 50, "every request in flight") => {}
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    SignOut,
    Delete,
    Mode,
    Address,
    Kind,
}

/// Whatever removes the credential while the provider is being asked, nothing
/// comes back.
async fn a_removal_during_a_refresh_leaves_no_credential(f: Fixture) {
    for (number, (change, answer)) in [
        Change::SignOut,
        Change::Delete,
        Change::Mode,
        Change::Address,
        Change::Kind,
    ]
    .into_iter()
    .flat_map(|change| [FRESH, INVALID_GRANT, Answer::Broken].map(|answer| (change, answer)))
    .enumerate()
    {
        let connection = oauth(&f, &format!("removed {number}"), McpCredentialMode::Private).await;
        let id = &connection.connection_id;
        seed(&f, &connection, &f.a, &credential(Some(0))).await;
        let endpoint = Endpoint::held(answer);
        let authorizer = McpAuthorizer::new(endpoint.clone());
        let use_ = call(&authorizer, &f, &f.a, &connection);
        let removal = async {
            endpoint.arrived().await;
            let update = |endpoint: &str, auth_kind| McpConnectionUpdate {
                name: connection.name.clone(),
                slug: None,
                endpoint: endpoint.into(),
                auth_kind,
                credential_mode: connection.credential_mode,
                loaded: connection.settings(),
            };
            match change {
                Change::SignOut => clear_own_token(&f.db, &f.a, id).await.unwrap(),
                Change::Delete => delete_connection(&f.db, &f.admin, id).await.unwrap(),
                Change::Mode => {
                    let mut input = update(&connection.endpoint, connection.auth_kind);
                    input.credential_mode = McpCredentialMode::Shared;
                    update_connection(&f.db, &f.admin, Deployment::KyomiCloud, id, input)
                        .await
                        .unwrap();
                }
                Change::Address => {
                    update_connection(
                        &f.db,
                        &f.admin,
                        Deployment::KyomiCloud,
                        id,
                        update("https://resource.example.com/moved", McpAuthKind::Oauth),
                    )
                    .await
                    .unwrap();
                }
                Change::Kind => {
                    update_connection(
                        &f.db,
                        &f.admin,
                        Deployment::KyomiCloud,
                        id,
                        update(RESOURCE, McpAuthKind::Bearer),
                    )
                    .await
                    .unwrap();
                }
            }
            endpoint.answer_one();
        };
        let (result, ()) = tokio::join!(use_, removal);
        assert!(result.is_err(), "{change:?}");
        assert_eq!(f.rows(id).await, 0, "{change:?}");
        assert_eq!(endpoint.calls(), 1);
    }
    f.cleanup().await;
}
on_both_databases!(a_removal_during_a_refresh_leaves_no_credential);

/// The change holds the connection's lock, uncommitted, while the refresh
/// tries to store its tokens.
async fn a_commit_racing_a_change_stores_no_refresh(f: Fixture) {
    for (name, change) in [
        (
            "address",
            "UPDATE mcp_connections SET endpoint = 'https://resource.example.com/moved' WHERE connection_id = $1",
        ),
        (
            "mode",
            "UPDATE mcp_connections SET credential_mode = 'private' WHERE connection_id = $1",
        ),
    ] {
        let connection = signed_in(&f, name, 0).await;
        let id = &connection.connection_id;
        let endpoint = Endpoint::held(FRESH);
        let authorizer = McpAuthorizer::new(endpoint.clone());
        let mut use_ = Box::pin(call(&authorizer, &f, &f.a, &connection));
        tokio::select! {
            _ = &mut use_ => panic!("answered before the provider did"),
            _ = endpoint.arrived() => {}
        }
        let release = endpoint.clone();
        let result = save_during_change(&f, change, id, async move {
            release.answer_one();
            use_.await.map(|_| ()).map_err(|error| match error {
                McpAuthorizationError::Internal(error) => error,
                other => Error::BadRequest(other.to_string()),
            })
        })
        .await;
        assert!(result.is_err(), "{name}");
        assert_eq!(f.rows(id).await, 0, "{name}");
    }
    f.cleanup().await;
}
on_both_databases!(a_commit_racing_a_change_stores_no_refresh);

async fn each_private_credential_is_renewed_on_its_own(f: Fixture) {
    let connection = oauth(&f, "Private", McpCredentialMode::Private).await;
    seed(&f, &connection, &f.a, &credential(Some(0))).await;
    seed(&f, &connection, &f.b, &credential(Some(0))).await;
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    assert_eq!(
        call(&authorizer, &f, &f.a, &connection).await.unwrap(),
        "Bearer access-1"
    );
    let other = stored_credential(&f, &f.b, &connection).await.unwrap();
    assert_eq!(other.access_token, "access-0");
    assert_eq!(
        call(&authorizer, &f, &f.b, &connection).await.unwrap(),
        "Bearer access-2"
    );
    let first = stored_credential(&f, &f.a, &connection).await.unwrap();
    assert_eq!(first.access_token, "access-1");
    f.cleanup().await;
}
on_both_databases!(each_private_credential_is_renewed_on_its_own);

async fn an_outsider_resolves_nothing(f: Fixture) {
    let connection = signed_in(&f, "Shared", 0).await;
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let result = call(&authorizer, &f, &f.outsider, &connection).await;
    assert!(matches!(result, Err(McpAuthorizationError::ConnectionNotFound)));
    db_execute!(
        f.db,
        "UPDATE users SET active = FALSE WHERE user_id = $1",
        &f.a.user_id
    )
    .unwrap();
    let result = call(&authorizer, &f, &f.a, &connection).await;
    assert!(matches!(result, Err(McpAuthorizationError::ConnectionNotFound)));
    assert_eq!(endpoint.calls(), 0);
    f.cleanup().await;
}
on_both_databases!(an_outsider_resolves_nothing);

async fn a_new_sign_in_clears_a_refresh_claim(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let sign_in = service(provider.clone());
    let connection = signed_in(&f, "Shared", 0).await;
    claim(&f, &connection, 60).await;
    let started = start(&sign_in, &f, &f.admin, &connection).await;
    sign_in
        .callback(&f.db, &f.admin, callback(&started), &KEY)
        .await
        .unwrap();
    let row = state(&f, &connection).await;
    assert_eq!(row.refresh_claim, None);
    assert_eq!(row.refresh_claim_expires_at, None);
    f.cleanup().await;
}
on_both_databases!(a_new_sign_in_clears_a_refresh_claim);

/// Connections without sign-in resolve through the same call.
async fn other_kinds_of_connection_send_what_is_stored(f: Fixture) {
    let endpoint = Endpoint::new(FRESH);
    let authorizer = McpAuthorizer::new(endpoint.clone());
    let open = new_connection(&f, "Open", McpCredentialMode::Shared, McpAuthKind::None).await;
    let authorization = authorizer
        .authorization(&f.db, &f.ws, &f.a.user_id, &open.connection_id, &KEY)
        .await
        .unwrap();
    assert_eq!(authorization.header, None);
    assert_eq!(authorization.endpoint, RESOURCE);
    let bearer = new_connection(&f, "Bearer", McpCredentialMode::Shared, McpAuthKind::Bearer).await;
    let result = call(&authorizer, &f, &f.a, &bearer).await;
    assert!(
        matches!(result, Err(McpAuthorizationError::NotSignedIn)),
        "{result:?}"
    );
    set_shared_token(
        &f.db,
        &f.admin,
        &bearer.connection_id,
        RESOURCE,
        "pasted",
        &KEY,
    )
    .await
    .unwrap();
    assert_eq!(
        call(&authorizer, &f, &f.a, &bearer).await.unwrap(),
        "Bearer pasted"
    );
    assert_eq!(endpoint.calls(), 0);
    f.cleanup().await;
}
on_both_databases!(other_kinds_of_connection_send_what_is_stored);

async fn no_token_or_secret_reaches_a_log_or_error(f: Fixture) {
    let logs = kyomi_test_tracing::capture_tracing();
    let mut errors = String::new();
    for (number, answer) in [
        FRESH,
        INVALID_GRANT,
        Answer::Broken,
        Answer::Refusal(401, "invalid_client"),
    ]
    .into_iter()
    .enumerate()
    {
        let connection = oauth(&f, &format!("logged {number}"), McpCredentialMode::Shared).await;
        let mut stored = credential(Some(0));
        stored.auth_method = "client_secret_basic".into();
        stored.client_secret = Some(CLIENT_SECRET.into());
        seed(&f, &connection, &f.admin, &stored).await;
        let authorizer = McpAuthorizer::new(Endpoint::new(answer));
        if let Err(error) = call(&authorizer, &f, &f.a, &connection).await {
            errors.push_str(&format!("{error} {error:?}"));
        }
    }
    let events: String = logs.events().into_iter().map(|(_, m)| m + "\n").collect();
    assert!(events.contains("MCP token refresh failed"), "{events}");
    for secret in ["access-", "refresh-", CLIENT_SECRET, "remote secret", "Basic "] {
        assert!(!events.contains(secret), "{secret}: {events}");
        assert!(!errors.contains(secret), "{secret}: {errors}");
    }
    f.cleanup().await;
}
on_both_databases!(no_token_or_secret_reaches_a_log_or_error);
