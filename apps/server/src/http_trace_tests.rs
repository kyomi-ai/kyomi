// SPDX-License-Identifier: AGPL-3.0-or-later
//! Drive the installed production build_router TraceLayer, not its span helper.
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use tracing::{
    field::{Field, Visit},
    instrument::WithSubscriber,
};
use tracing_subscriber::{
    Layer,
    layer::{Context, SubscriberExt},
};

#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<String>>>);
impl Visit for Capture {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}={value:?}", field.name()));
    }
}
impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::Id,
        _context: Context<'_, S>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(format!("span={}", attributes.metadata().name()));
        attributes.record(&mut self.clone());
    }
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        event.record(&mut self.clone());
    }
}
#[tokio::test]
async fn mcp_connection_oauth_global_http_span_omits_query_headers_and_bodies() {
    let app = super::build_router(
        crate::test_support::app_state().await,
        super::ServerExtras::default(),
    );
    let fields = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(Capture(fields.clone()));
    let request = axum::http::Request::builder()
        .uri("/api/v1/mcp-connections/oauth/callback?code=test-private-code&state=test-private-state")
        .header("authorization", "Bearer test-private-login-token")
        .body(axum::body::Body::from("test-private-token-body"))
        .unwrap();
    let response = async { app.oneshot(request).await.unwrap() }
        .with_subscriber(subscriber)
        .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let recorded = fields.lock().unwrap().join(" ");
    // Positive controls make a missing/uninstalled trace layer fail too.
    assert!(recorded.contains("span=http_request"));
    assert!(recorded.contains("method=GET"));
    assert!(recorded.contains("path=\"/api/v1/mcp-connections/oauth/callback\""));
    for secret in [
        "test-private-code",
        "test-private-state",
        "test-private-login-token",
        "test-private-token-body",
        "?code=",
    ] {
        assert!(!recorded.contains(secret));
    }
}
