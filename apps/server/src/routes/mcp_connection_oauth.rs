// SPDX-License-Identifier: AGPL-3.0-or-later
//! Browser/provider integration only. All OAuth decisions live in kyomi-auth,
//! shared with server-function callers; neither inbound OAuth nor datasource flows.
use axum::{
    Form, Json, Router,
    extract::{
        FromRef, FromRequestParts, Path, Query, State,
        rejection::{FormRejection, QueryRejection},
    },
    http::{StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use kyomi_auth::{
    mcp_connection_oauth::{OAuthService, SIGN_IN_UNAVAILABLE},
    mcp_connection_service::get_connection,
    middleware::{AuthState, AuthUser},
};
use kyomi_core::{Error, Result};
use kyomi_types::mcp_connection::{McpCredentialMode, mcp_settings_path};
use kyomi_types::mcp_connection_oauth::{McpOAuthCallback, StartMcpOAuth};
use kyomi_ui::{components::Button, pages::auth::auth_layout::AuthLayout};
use leptos::prelude::*;
use serde::Deserialize;
use std::sync::Arc;

/// Small integration state also used by actual route contract fixtures.
#[derive(Clone)]
pub struct OAuthRouteState {
    pub auth: AuthState,
    pub key: Arc<[u8; 32]>,
    pub service: Option<Arc<OAuthService>>,
}
impl FromRef<OAuthRouteState> for AuthState {
    fn from_ref(state: &OAuthRouteState) -> Self {
        state.auth.clone()
    }
}
impl OAuthRouteState {
    fn service(&self) -> Result<&OAuthService> {
        self.service
            .as_deref()
            .ok_or_else(|| Error::BadRequest(SIGN_IN_UNAVAILABLE.into()))
    }
}
pub fn production(state: &crate::state::AppState) -> Router<crate::state::AppState> {
    let service = state
        .mcp
        .sign_in_service(&state.config)
        .map_err(|_| {
            tracing::warn!(
                category = "mcp_connection_oauth_initialization",
                "MCP sign-in unavailable: check Kyomi's address and operator client configuration"
            );
        })
        .ok()
        .map(Arc::new);
    routes(OAuthRouteState {
        auth: AuthState::from_ref(state),
        key: state.encryption_key.clone(),
        service,
    })
}
/// No AppState or network construction is hidden in handlers. Tests inject the
/// same orchestration service with a deterministic safe transport boundary.
pub fn routes<S: Clone + Send + Sync + 'static>(state: OAuthRouteState) -> Router<S> {
    Router::new()
        .route("/{connection}/connect", get(connect))
        .route("/callback", get(callback_landing))
        .route("/callback/complete", post(callback))
        .route("/client-metadata.json", get(client_metadata))
        .layer(middleware::from_fn(private_response))
        .with_state(state)
}
/// The callback's `code` and `state` never leave in a `Referer`, while the
/// completion form still posts with Kyomi's `Origin`.
const REFERRER_POLICY: &str = "strict-origin";
async fn private_response(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static(REFERRER_POLICY),
    );
    response
}

/// The sign-in window of Settings opens these pages, so everything said in it
/// is a readable page.
fn page(status: StatusCode, message: &str) -> Response {
    let message = message.to_owned();
    let owner = Owner::new();
    let body = owner.with(|| {
        view! {
            <AuthLayout
                title=Signal::derive(|| "Sign-in did not finish".to_string())
                subtitle=Signal::derive(|| "Close this window and try again from Settings.".to_string())
            >
                <p class="text-sm text-muted-foreground">{message}</p>
            </AuthLayout>
        }
        .to_html()
    });
    let document = crate::leptos_frontend::scriptless_auth_document(
        "MCP sign-in · Kyomi",
        REFERRER_POLICY,
        &body,
    );
    (status, Html(document)).into_response()
}

/// [`page`] for a refusal, with its status and the message meant for a person.
fn refused(error: Error) -> Response {
    let message = error.user_message().to_owned();
    page(error.into_response().status(), &message)
}

/// Refuses anything but a navigation from Kyomi's own pages. It runs before the
/// handler's other extractors, so nothing is read or done for another site.
struct SameOrigin;
impl<S: Send + Sync> FromRequestParts<S> for SameOrigin {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> std::result::Result<Self, Response> {
        if parts
            .headers
            .get("sec-fetch-site")
            .is_some_and(|value| value == "same-origin")
        {
            Ok(Self)
        } else {
            Err(page(
                StatusCode::FORBIDDEN,
                "A sign-in can only be started from Kyomi's Settings page.",
            ))
        }
    }
}

/// What the person agreed to in Settings: the server, its sign-in provider and
/// the access asked for.
#[derive(Deserialize)]
struct Consent {
    resource: String,
    issuer: String,
    /// The scopes, separated by spaces.
    scope: String,
    /// Whether it was the shared sign-in or the person's own.
    mode: McpCredentialMode,
}

/// The sign-in window's first page: start the sign-in the person just agreed to
/// and go to the provider.
async fn connect(
    _: SameOrigin,
    State(state): State<OAuthRouteState>,
    user: std::result::Result<AuthUser, Error>,
    Path(id): Path<String>,
    consent: std::result::Result<Query<Consent>, QueryRejection>,
) -> Response {
    let user = match user {
        Ok(user) => user,
        Err(error) => return refused(error),
    };
    let Ok(Query(consent)) = consent else {
        return page(
            StatusCode::BAD_REQUEST,
            "The sign-in request is incomplete.",
        );
    };
    match start(&state, &user, &id, consent).await {
        Ok(authorization_url) => Redirect::to(&authorization_url).into_response(),
        Err(error) => refused(error),
    }
}

async fn start(
    state: &OAuthRouteState,
    user: &AuthUser,
    id: &str,
    consent: Consent,
) -> Result<String> {
    let service = state.service()?;
    let connection = get_connection(&state.auth.db, user, id).await?;
    let input = StartMcpOAuth {
        scopes: consent
            .scope
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        resource: consent.resource,
        issuer: consent.issuer,
        credential_mode: consent.mode,
        return_to: mcp_settings_path(&connection.slug),
    };
    let started = service
        .start(&state.auth.db, user, id, input, &state.key)
        .await?;
    Ok(started.authorization_url)
}

/// An authorization-server redirect is cross-site: Strict login cookies are
/// withheld. A scriptless same-origin form restores the normal cookie context,
/// then the completion handler authenticates identity before any exchange.
async fn callback_landing(
    State(state): State<OAuthRouteState>,
    query: std::result::Result<Query<McpOAuthCallback>, QueryRejection>,
) -> Response {
    if let Err(error) = state.service() {
        return refused(error);
    }
    let Ok(Query(query)) = query else {
        return refused(Error::BadRequest(
            "OAuth callback parameters are invalid".into(),
        ));
    };
    if query.state.len() < 32
        || query.state.len() > 1024
        || query.code.as_ref().is_some_and(|value| value.len() > 8192)
        || query.iss.as_ref().is_some_and(|value| value.len() > 4096)
    {
        return refused(Error::BadRequest(
            "OAuth callback parameters are invalid".into(),
        ));
    }
    // Someone who refused at the provider has nothing to complete; the form
    // only takes them back.
    let (heading, subtitle, button, document_title) = if query.error.is_some() {
        (
            "Sign-in was not completed",
            "Return to Kyomi. You can start the sign-in again from there.",
            "Return to Kyomi",
            "Sign-in was not completed · Kyomi",
        )
    } else {
        (
            "Complete your MCP connection",
            "Continue with your current Kyomi account to finish connecting.",
            "Complete connection",
            "Complete MCP connection · Kyomi",
        )
    };
    let owner = Owner::new();
    let body=owner.with(|| view! {
        <AuthLayout
            title=Signal::derive(move || heading.to_string())
            subtitle=Signal::derive(move || subtitle.to_string())
        >
            <form method="post" action="/api/v1/mcp-connections/oauth/callback/complete" autocomplete="off">
                <input type="hidden" name="state" value=query.state/>
                {query.code.map(|value| view! {<input type="hidden" name="code" value=value/>})}
                {query.iss.map(|value| view! {<input type="hidden" name="iss" value=value/>})}
                {query.error.map(|_| view! {<input type="hidden" name="error" value="access_denied"/>})}
                <Button button_type="submit" class="w-full">{button}</Button>
            </form>
        </AuthLayout>
    }.to_html());
    Html(crate::leptos_frontend::scriptless_auth_document(
        document_title,
        REFERRER_POLICY,
        &body,
    ))
    .into_response()
}
async fn callback(
    State(state): State<OAuthRouteState>,
    user: std::result::Result<AuthUser, Error>,
    parts: axum::http::HeaderMap,
    query: std::result::Result<Form<McpOAuthCallback>, FormRejection>,
) -> Response {
    let user = match user {
        Ok(user) => user,
        Err(error) => return refused(error),
    };
    let service = match state.service() {
        Ok(service) => service,
        Err(error) => return refused(error),
    };
    if parts
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(service.settings().public_origin.as_str())
    {
        return refused(Error::Forbidden(
            "OAuth completion requires the same-origin browser".into(),
        ));
    }
    let Ok(Form(query)) = query else {
        return refused(Error::BadRequest(
            "OAuth callback parameters are invalid".into(),
        ));
    };
    match service
        .callback(&state.auth.db, &user, query, &state.key)
        .await
    {
        Ok(return_to) => finished(&return_to, "done"),
        // The person's own sign-in, which the provider refused or did not
        // complete: back to Settings, which says so. Its words stay here.
        Err(failure) => match failure.return_to {
            Some(return_to) => finished(&return_to, "failed"),
            None => refused(failure.error),
        },
    }
}

/// Back to where the sign-in started, with how it ended.
fn finished(return_to: &str, outcome: &str) -> Response {
    let separator = if return_to.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{return_to}{separator}sign_in={outcome}")).into_response()
}
async fn client_metadata(
    State(state): State<OAuthRouteState>,
) -> Result<(StatusCode, Json<serde_json::Value>)> {
    let settings = state.service()?.settings();
    if settings.client_metadata_url.is_none() {
        return Err(Error::NotFound(
            "OAuth client metadata document is not configured".into(),
        ));
    }
    Ok((StatusCode::OK, Json(settings.metadata_document())))
}
