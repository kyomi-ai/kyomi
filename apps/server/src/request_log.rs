// SPDX-License-Identifier: AGPL-3.0-or-later

//! One log line per request, and the count of refused requests per address
//! that the probing alert is built on.

use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use kyomi_auth::connect_token::ConnectTokenService;
use kyomi_auth::email_service::EmailService;
use kyomi_auth::notifications::AdminNoticeRoute;
use kyomi_auth::security_alerts;
use kyomi_auth::security_events::RefusedTally;

use crate::connect::extract_bearer_token;
use crate::middleware::auth_refresh::extract_cookie;
use crate::state::AppState;

/// Uptime probes; logging them would only be noise.
pub(crate) const HEALTH_PATHS: [&str; 3] = ["/api/health", "/health", "/api/v1/health"];

/// State for [`log_request`].
#[derive(Clone)]
pub struct RequestMonitor {
    jwt_secret: Arc<str>,
    connect_token: Option<Arc<ConnectTokenService>>,
    client_ip_header: Option<HeaderName>,
    tally: Arc<RefusedTally>,
}

impl RequestMonitor {
    pub fn new(state: &AppState) -> Self {
        Self {
            jwt_secret: state.config.jwt_secret.as_str().into(),
            connect_token: state.connect_token.clone(),
            client_ip_header: state.config.client_ip_header.clone(),
            tally: Arc::default(),
        }
    }

    /// The counts gathered from requests and not yet written.
    pub fn tally(&self) -> Arc<RefusedTally> {
        self.tally.clone()
    }

    /// Start the task that writes the counts gathered from requests, alerts
    /// the operator about failed logins and probing, and prunes the records
    /// behind those alerts. Every server that serves requests through
    /// [`log_request`] must start it, or its counts are never written, and
    /// await the handle after `shutdown` resolves so the last counts are.
    pub fn spawn_alerting(
        &self,
        state: &AppState,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let db = state.db.clone();
        let route = AdminNoticeRoute::from_config(&state.config);
        let tally = self.tally.clone();
        tokio::spawn(async move {
            security_alerts::run(db, route, EmailService::from_env(), tally, shutdown).await;
            tracing::info!("Security alert task stopped");
        })
    }
}

/// What a request presented, as far as counting refusals needs it.
struct Credentials {
    /// Any credential at all.
    presented: bool,
    /// A token this server signed, expired or revoked though it may be.
    signed: bool,
    /// The hash of a presented refresh token.
    refresh_token_hash: Option<String>,
}

impl Credentials {
    fn of(monitor: &RequestMonitor, headers: &HeaderMap, query: Option<&str>) -> Self {
        let cookies = &kyomi_core::constants::get().cookies;
        let bearer = extract_bearer_token(headers);
        // The WebSocket routes take their token in the query string.
        let query_token = query.and_then(|q| {
            q.split('&')
                .find_map(|pair| pair.strip_prefix("token="))
                .map(str::to_string)
        });
        let tokens: Vec<String> = [
            bearer,
            query_token,
            extract_cookie(headers, &cookies.access_token_name),
            extract_cookie(headers, &cookies.refresh_token_name),
        ]
        .into_iter()
        .flatten()
        .collect();

        let signed = tokens.iter().any(|token| {
            kyomi_auth::jwt::has_valid_signature(token, &monitor.jwt_secret)
                || monitor
                    .connect_token
                    .as_ref()
                    .is_some_and(|service| service.verify(token).is_ok())
        });
        let prefix = &kyomi_core::constants::get().jwt.refresh_token_prefix;
        let refresh_token_hash = tokens
            .iter()
            .find(|token| token.starts_with(prefix.as_str()))
            .map(|token| kyomi_auth::token_service::hash_refresh_token(token));

        Self {
            presented: headers.contains_key(header::AUTHORIZATION) || !tokens.is_empty(),
            signed,
            refresh_token_hash,
        }
    }
}

/// Whether a redirect sends the visitor to the login page.
fn redirects_to_login(response: &Response) -> bool {
    response.status().is_redirection()
        && response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<axum::http::Uri>().ok())
            .is_some_and(|uri| uri.path() == "/login")
}

/// Log the request (never its query string) and count it if it was refused.
pub async fn log_request(
    State(monitor): State<RequestMonitor>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if HEALTH_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let peer = kyomi_auth::request_meta::peer_addr(request.extensions());
    let ip = kyomi_auth::request_meta::extract_client_ip_with_header(
        request.headers(),
        peer,
        monitor.client_ip_header.as_ref(),
    );
    let credentials = Credentials::of(&monitor, request.headers(), request.uri().query());
    let started = Instant::now();

    let response = next.run(request).await;

    let status = response.status();
    tracing::info!(
        method = %method,
        path = %path,
        status = status.as_u16(),
        duration_ms = started.elapsed().as_millis() as u64,
        client_ip = %ip,
        "request"
    );

    match status {
        // A connected app retrying a token that expired or was revoked is a
        // real client, not someone probing.
        StatusCode::UNAUTHORIZED => {
            if !credentials.signed {
                monitor.tally.record(&ip, credentials.refresh_token_hash);
            }
        }
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::TOO_MANY_REQUESTS => {
            monitor.tally.record(&ip, None);
        }
        _ => {
            if !credentials.presented && redirects_to_login(&response) {
                monitor.tally.record(&ip, None);
            }
        }
    }

    response
}
