// SPDX-License-Identifier: AGPL-3.0-or-later

//! A conforming OAuth provider and the protected MCP address it guards.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use kyomi_mcp_client::{HttpRequest, HttpResponse, HttpTransport};
use serde_json::json;

use crate::{FakeMcp, response};

/// The provider's issuer. Its endpoints are below it.
pub const ISSUER: &str = "https://provider.example.com";

/// What the provider answers for one protected MCP address. It offers the
/// scope `read`, registers clients and grants a token for any code.
pub struct FakeOAuth {
    resource: &'static str,
    access_token: &'static str,
    /// Answers the requests that carry a token.
    mcp: Option<Arc<FakeMcp>>,
    /// Makes the token endpoint refuse with `invalid_grant`.
    pub refuse_token: AtomicBool,
    requests: AtomicUsize,
    tokens_granted: AtomicUsize,
}

impl FakeOAuth {
    pub fn new(resource: &'static str, access_token: &'static str) -> Self {
        Self {
            resource,
            access_token,
            mcp: None,
            refuse_token: AtomicBool::new(false),
            requests: AtomicUsize::new(0),
            tokens_granted: AtomicUsize::new(0),
        }
    }

    /// Requests with a token are answered by `mcp`.
    pub fn in_front_of(mut self, mcp: Arc<FakeMcp>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn tokens_granted(&self) -> usize {
        self.tokens_granted.load(Ordering::SeqCst)
    }
}

fn origin_of(resource: &str) -> String {
    url::Url::parse(resource)
        .expect("resource url")
        .origin()
        .ascii_serialization()
}

#[async_trait]
impl HttpTransport for FakeOAuth {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, kyomi_mcp_client::Error> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if request.authorization.is_some() {
            let mcp = self.mcp.as_ref().filter(|_| request.url == self.resource);
            return mcp
                .expect("a credential goes to the MCP server only")
                .execute(request)
                .await;
        }
        let metadata = format!("{}/metadata", origin_of(self.resource));
        let url = request.url.as_str();
        let provider = url.strip_prefix(ISSUER).unwrap_or_default();
        let (status, body) = match provider {
            _ if url == self.resource => (401, json!({})),
            _ if url == metadata => (
                200,
                json!({
                    "resource": self.resource,
                    "authorization_servers": [ISSUER],
                    "scopes_supported": ["read"],
                }),
            ),
            "/.well-known/oauth-authorization-server" => (
                200,
                json!({
                    "issuer": ISSUER,
                    "authorization_endpoint": format!("{ISSUER}/authorize"),
                    "token_endpoint": format!("{ISSUER}/token"),
                    "registration_endpoint": format!("{ISSUER}/register"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "authorization_response_iss_parameter_supported": true,
                }),
            ),
            "/register" => (
                201,
                json!({"client_id": "test-registered-client", "token_endpoint_auth_method": "none"}),
            ),
            "/token" if self.refuse_token.load(Ordering::SeqCst) => (
                400,
                json!({"error": "invalid_grant", "error_description": "provider-secret-words"}),
            ),
            "/token" => {
                self.tokens_granted.fetch_add(1, Ordering::SeqCst);
                let form = url::form_urlencoded::parse(&request.body).collect::<HashMap<_, _>>();
                assert_eq!(form.get("resource").expect("resource"), self.resource);
                assert!(!form.contains_key("access_token"));
                (
                    200,
                    json!({
                        "access_token": self.access_token,
                        "refresh_token": format!("{}-refresh", self.access_token),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": "read",
                    }),
                )
            }
            _ => (404, json!({})),
        };
        let mut answer = response(status, body);
        if url == self.resource {
            answer.www_authenticate = Some(format!(
                "Bearer resource_metadata=\"{metadata}\", scope=\"read\""
            ));
        }
        Ok(answer)
    }
}
