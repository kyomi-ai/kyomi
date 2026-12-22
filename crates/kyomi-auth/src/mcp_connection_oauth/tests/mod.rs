// SPDX-License-Identifier: AGPL-3.0-or-later
//! The real services on both databases, against a conforming provider fixture.
use super::*;
mod addresses;
mod flows;
mod metadata;
mod provider_conformance;
mod races;
mod refresh;
use crate::mcp_connection_service::tests::{Fixture, on_both_databases};
use crate::mcp_connection_service::{create_connection, resolve_credential};
use kyomi_core::{db_execute, db_fetch_optional, db_fetch_scalar};
use kyomi_types::mcp_connection::NewMcpConnection;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const KEY: [u8; 32] = [41; 32];
const RESOURCE: &str = "https://resource.example.com/mcp";
const ROOT_RESOURCE: &str = "https://resource.example.com";
const ISSUER: &str = "https://accounts.example.com/tenant";
const ATTACKER_ISSUER: &str = "https://attacker.example.com/tenant";
const ORIGIN: &str = "https://kyomi.example.com";
const TOKEN: &str = "test-remote-access-token";
const RETURN_TO: &str = "/settings/profile?mcp=connected";

#[derive(Default)]
struct Provider {
    requests: Mutex<Vec<HttpRequest>>,
    token_calls: AtomicUsize,
    unsupported: AtomicBool,
    bad_issuer: AtomicBool,
    bad_resource: AtomicBool,
    malicious_endpoint: AtomicBool,
    http_authorization_server: AtomicBool,
    over_scoped: AtomicBool,
    fail_token: AtomicBool,
    hold_token: AtomicBool,
    hold_discovery: AtomicBool,
    mix_up: AtomicBool,
    omit_issuer_support: AtomicBool,
    cimd: AtomicBool,
    root_resource: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
fn response(status: u16, value: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        content_type: "application/json".into(),
        session_id: None,
        body: serde_json::to_vec(&value).unwrap(),
        www_authenticate: None,
        retry_after: None,
    }
}
#[async_trait::async_trait]
impl HttpTransport for Provider {
    async fn execute(
        &self,
        request: HttpRequest,
    ) -> std::result::Result<HttpResponse, kyomi_mcp_client::Error> {
        assert!(
            request.authorization.is_none(),
            "no login or other resource bearer may be forwarded"
        );
        let uri = Url::parse(&request.url).unwrap();
        let path = uri.path().to_owned();
        assert_eq!(uri.scheme(), "https");
        let body = request.body.clone();
        self.requests.lock().unwrap().push(request);
        Ok(match path.as_str() {
            "/mcp" | "/" => {
                if self.hold_discovery.load(Ordering::SeqCst) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                let mut value = response(401, serde_json::json!({}));
                value.www_authenticate = Some("Bearer resource_metadata=\"https://resource.example.com/metadata\", scope=\"read write\"".into());
                value
            }
            "/metadata" => response(
                200,
                serde_json::json!({"resource":if self.bad_resource.load(Ordering::SeqCst) {"https://other.example.com/mcp"}else if self.root_resource.load(Ordering::SeqCst) {ROOT_RESOURCE}else{RESOURCE},"authorization_servers":[if self.http_authorization_server.load(Ordering::SeqCst) {"http://accounts.example.com/tenant"}else if self.mix_up.load(Ordering::SeqCst) {ATTACKER_ISSUER}else{ISSUER}],"scopes_supported":["read","write"]}),
            ),
            "/.well-known/oauth-authorization-server/tenant" => response(
                200,
                serde_json::json!({"issuer":if self.bad_issuer.load(Ordering::SeqCst) {"https://other.example.com"}else if self.mix_up.load(Ordering::SeqCst) {ATTACKER_ISSUER}else{ISSUER},"authorization_endpoint":if self.malicious_endpoint.load(Ordering::SeqCst) {"http://other.example.com/authorize"}else{"https://accounts.example.com/authorize"},"token_endpoint":if self.mix_up.load(Ordering::SeqCst) {"https://attacker.example.com/steal-token"}else{"https://accounts.example.com/token"},"registration_endpoint":if self.unsupported.load(Ordering::SeqCst) {None}else{Some("https://accounts.example.com/register")},"client_id_metadata_document_supported":self.cimd.load(Ordering::SeqCst),"response_types_supported":["code"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],"authorization_response_iss_parameter_supported":!self.omit_issuer_support.load(Ordering::SeqCst)}),
            ),
            "/register" => {
                let asked: serde_json::Value = serde_json::from_slice(&body).unwrap();
                response(
                    201,
                    serde_json::json!({"client_id":"test-dcr-client","redirect_uris":asked["redirect_uris"],"scope":"read"}),
                )
            }
            "/token" => {
                self.token_calls.fetch_add(1, Ordering::SeqCst);
                if self.hold_token.load(Ordering::SeqCst) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                if self.fail_token.load(Ordering::SeqCst) {
                    return Ok(response(400, serde_json::json!({"error":"invalid_grant"})));
                }
                response(
                    200,
                    serde_json::json!({"access_token":TOKEN,"refresh_token":"test-remote-refresh-token","token_type":"Bearer","expires_in":3600,"scope":if self.over_scoped.load(Ordering::SeqCst) {"read write"}else{"read"}}),
                )
            }
            _ => response(404, serde_json::json!({})),
        })
    }
}

fn settings_for(origin: &str) -> OAuthSettings {
    OAuthSettings::new(origin, Deployment::SelfHosted).unwrap()
}
fn service(provider: Arc<Provider>) -> OAuthService {
    OAuthService::new(
        provider,
        OAuthSettings::new(ORIGIN, Deployment::KyomiCloud).unwrap(),
    )
}
fn input() -> StartMcpOAuth {
    StartMcpOAuth {
        resource: RESOURCE.into(),
        issuer: ISSUER.into(),
        scopes: vec!["read".into()],
        consent: true,
        return_to: RETURN_TO.into(),
    }
}
fn query_param(start: &McpOAuthStarted, name: &str) -> String {
    Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .unwrap()
        .1
        .into_owned()
}
fn callback(start: &McpOAuthStarted) -> McpOAuthCallback {
    McpOAuthCallback {
        state: query_param(start, "state"),
        code: Some("test-authorization-code".into()),
        iss: Some(ISSUER.into()),
        error: None,
    }
}

async fn new_connection(
    f: &Fixture,
    name: &str,
    mode: McpCredentialMode,
    kind: McpAuthKind,
) -> McpConnection {
    create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        NewMcpConnection {
            name: name.into(),
            slug: None,
            endpoint: RESOURCE.into(),
            auth_kind: kind,
            credential_mode: mode,
        },
    )
    .await
    .unwrap()
}
async fn oauth(f: &Fixture, name: &str, mode: McpCredentialMode) -> McpConnection {
    new_connection(f, name, mode, McpAuthKind::Oauth).await
}
async fn start(
    service: &OAuthService,
    f: &Fixture,
    auth: &AuthUser,
    connection: &McpConnection,
) -> McpOAuthStarted {
    service
        .start(&f.db, auth, &connection.connection_id, input(), &KEY)
        .await
        .unwrap()
}
/// Why a callback that stores nothing: the provider's answer is never echoed.
async fn refused(
    service: &OAuthService,
    f: &Fixture,
    auth: &AuthUser,
    query: McpOAuthCallback,
) -> Error {
    let error = service
        .callback(&f.db, auth, query, &KEY)
        .await
        .expect_err("the callback must fail");
    let text = error.to_string();
    assert!(!text.contains(TOKEN) && !text.contains("remote secret"), "{text}");
    error
}
async fn stored_credential(
    f: &Fixture,
    user: &AuthUser,
    connection: &McpConnection,
) -> Option<Credential> {
    resolve_credential(
        &f.db,
        &f.ws,
        &user.user_id,
        &connection.connection_id,
        &KEY,
    )
    .await
    .unwrap()
    .credential
    .map(|c| serde_json::from_str(c.secret.expose()).unwrap())
}
