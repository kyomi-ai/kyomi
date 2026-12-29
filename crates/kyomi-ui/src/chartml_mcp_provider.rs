// SPDX-License-Identifier: AGPL-3.0-or-later

//! The ChartML provider for `mcp` sources: it posts the source's connection,
//! tool, arguments and `result:` block to `POST /api/v1/mcp-data` and reads the
//! table back as Arrow IPC.
//!
//! [`configured_chartml`](crate::chartml_provider::configured_chartml) registers
//! one on every ChartML instance it builds, which is one per chart. ChartML
//! draws a failure as a tile of its own wording around the message, so the
//! provider also records each failure, and [`mcp_error_view`] has the chart
//! draw Kyomi's tile in place of ChartML's for those.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use chartml_core::data::DataTable;
use chartml_core::{DataSourceProvider, FetchError, FetchRequest, FetchResult};
use chartml_leptos::{ChartError, ErrorRenderer};
use kyomi_ui_components::components::alert::{Alert, AlertVariant};
use kyomi_types::mcp_connection::mcp_settings_path;
use kyomi_ui_components::components::button::{Button, ButtonLink, ButtonSize, ButtonVariant};
use leptos::prelude::*;
use serde_json::{Value, json};

/// Why `POST /api/v1/mcp-data` gave no table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpQueryError {
    /// The text of the chart's tile.
    pub message: String,
    /// The connection's slug, when the viewer can put this right by signing in
    /// to it themselves.
    pub sign_in_to: Option<String>,
}

/// The failure a refusal of `POST /api/v1/mcp-data` carries: its message, and,
/// when its `{ error, code }` body says the viewer can sign in, the connection
/// the request named.
pub fn mcp_refusal(message: String, request: &Value, body: Option<&Value>) -> McpQueryError {
    let can_sign_in = body.and_then(|body| body.get("can_sign_in")) == Some(&Value::Bool(true));
    McpQueryError {
        message,
        sign_in_to: request
            .get("connection")
            .and_then(Value::as_str)
            .filter(|_| can_sign_in)
            .map(str::to_owned),
    }
}

/// The request behind the provider, so a test can stand in for the browser.
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub trait McpQuerier: Send + Sync {
    async fn query(&self, body: Value) -> Result<DataTable, McpQueryError>;
}

/// The browser's [`McpQuerier`]. Charts are not run during server rendering.
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpMcpQuerier;

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl McpQuerier for HttpMcpQuerier {
    async fn query(&self, body: Value) -> Result<DataTable, McpQueryError> {
        #[cfg(target_arch = "wasm32")]
        {
            crate::arrow_fetch::fetch_mcp_data(&body).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = body;
            Err(McpQueryError {
                message: "MCP data is only fetched in the browser".to_string(),
                sign_in_to: None,
            })
        }
    }
}

/// The `mcp` failures of one chart, by the text ChartML draws for each.
#[derive(Clone, Debug, Default)]
pub struct McpFailures(Arc<Mutex<HashMap<String, McpQueryError>>>);

impl McpFailures {
    fn by_text(&self) -> std::sync::MutexGuard<'_, HashMap<String, McpQueryError>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `source` is `None` for a chart with one unnamed source.
    fn record(&self, source: Option<&str>, error: &McpQueryError) {
        let source = source.unwrap_or("source");
        let text = format!(
            "Data error: source '{source}' fetch failed: Data error: {}",
            error.message
        );
        self.by_text().insert(text, error.clone());
    }

    /// The `mcp` failure ChartML's tile is showing, when its text is one. A
    /// database source, the transform and the drawing fail with other texts.
    pub fn behind(&self, chartml_text: &str) -> Option<McpQueryError> {
        self.by_text().get(chartml_text).cloned()
    }
}

/// The body `POST /api/v1/mcp-data` takes, from a chart's data block.
fn request_body(request: &FetchRequest) -> Result<Value, FetchError> {
    let spec = &request.spec;
    let missing = |key: &str| FetchError::Other(format!("an mcp source requires `{key}`"));
    let connection = spec.mcp.as_deref().ok_or_else(|| missing("mcp"))?;
    let tool = spec.tool.as_deref().ok_or_else(|| missing("tool"))?;
    let result = spec.result.as_ref().ok_or_else(|| missing("result"))?;
    Ok(json!({
        "connection": connection,
        "tool": tool,
        "arguments": spec.arguments.clone().unwrap_or_else(|| json!({})),
        "result": result,
    }))
}

pub struct KyomiMcpProvider {
    querier: Arc<dyn McpQuerier>,
    failures: McpFailures,
}

impl KyomiMcpProvider {
    pub fn new(failures: McpFailures) -> Self {
        Self::with_querier(failures, Arc::new(HttpMcpQuerier))
    }

    pub fn with_querier(failures: McpFailures, querier: Arc<dyn McpQuerier>) -> Self {
        Self { querier, failures }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl DataSourceProvider for KyomiMcpProvider {
    async fn fetch(&self, request: FetchRequest) -> Result<FetchResult, FetchError> {
        let body = request_body(&request)?;
        let data = self.querier.query(body).await.map_err(|error| {
            self.failures.record(request.source_name.as_deref(), &error);
            FetchError::Other(error.message)
        })?;

        let mut metadata = HashMap::new();
        metadata.insert("rows_returned".to_string(), Value::from(data.num_rows()));
        #[cfg(target_arch = "wasm32")]
        metadata.insert("fetched_at_ms".to_string(), Value::from(js_sys::Date::now()));
        Ok(FetchResult { data, metadata })
    }
}

/// Kyomi's tile for a chart whose `mcp` source failed, in place of ChartML's.
/// Every other failure keeps ChartML's.
pub fn mcp_error_view(failures: McpFailures) -> ErrorRenderer {
    Arc::new(move |error: ChartError| {
        let failed = failures.behind(&error.message)?;
        Some(view! { <McpFailureTile error=failed on_retry=error.retry /> }.into_any())
    })
}

/// The tile of one `mcp` failure: its message, ChartML's retry, and the way to
/// sign in when the viewer can.
#[component]
pub(crate) fn McpFailureTile(error: McpQueryError, on_retry: Callback<()>) -> impl IntoView {
    view! {
        <div class="px-3 pb-3">
            <Alert variant=AlertVariant::Error>
                <p>{error.message}</p>
                <div class="mt-2 flex flex-wrap items-center gap-2">
                    <Button
                        variant=ButtonVariant::Outline
                        size=ButtonSize::Sm
                        on:click=move |_| on_retry.run(())
                    >
                        "Retry"
                    </Button>
                    {error.sign_in_to.map(|connection| view! {
                        <ButtonLink
                            href=mcp_settings_path(&connection)
                            variant=ButtonVariant::Link
                            size=ButtonSize::Sm
                        >
                            "Open settings"
                        </ButtonLink>
                    })}
                </div>
            </Alert>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use chartml_core::RenderOptions;

    use super::*;
    use crate::chartml_provider::configured_chartml;
    use crate::components::dashboard::markdown_renderer::substitute_params;

    /// Rows, or the message of a refusal and whether the viewer can sign in.
    type Answer = Result<(), (String, bool)>;

    /// A database that refuses, in the words an `mcp` refusal uses.
    struct DeniedDatabase;

    #[async_trait]
    impl DataSourceProvider for DeniedDatabase {
        async fn fetch(&self, _request: FetchRequest) -> Result<FetchResult, FetchError> {
            Err(FetchError::QueryFailed("Sign in to Trakkt".to_string()))
        }
    }

    /// Answers by tool name, in the order set for it, and records each body.
    #[derive(Default)]
    struct Server {
        answers: Mutex<HashMap<String, Vec<Answer>>>,
        asked: Mutex<Vec<Value>>,
        /// Tools that answer only after every other source has.
        slow: Vec<&'static str>,
    }

    impl Server {
        fn answering(tool: &str, answers: Vec<Answer>) -> Arc<Self> {
            let server = Self::default();
            server.set(tool, answers);
            Arc::new(server)
        }

        fn set(&self, tool: &str, answers: Vec<Answer>) {
            self.answers.lock().expect("lock").insert(tool.to_string(), answers);
        }
    }

    #[async_trait]
    impl McpQuerier for Server {
        async fn query(&self, body: Value) -> Result<DataTable, McpQueryError> {
            let tool = body["tool"].as_str().expect("tool").to_string();
            self.asked.lock().expect("lock").push(body.clone());
            if self.slow.contains(&tool.as_str()) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let answer = self
                .answers
                .lock()
                .expect("lock")
                .get_mut(&tool)
                .expect("an answer for the tool")
                .remove(0);
            match answer {
                Ok(()) => {
                    let row = [("n".to_string(), json!(1))].into_iter().collect();
                    Ok(DataTable::from_rows(&[row]).expect("table"))
                }
                Err((message, can_sign_in)) => {
                    let refused = json!({ "error": message, "can_sign_in": can_sign_in });
                    Err(mcp_refusal(message, &body, Some(&refused)))
                }
            }
        }
    }

    fn refusal(message: &str, can_sign_in: bool) -> Answer {
        Err((message.to_string(), can_sign_in))
    }

    /// One chart as the page builds it, with `server` in the browser's place.
    fn chart(server: Arc<Server>) -> (chartml_leptos::ChartMLRef, McpFailures) {
        let (chartml, failures) =
            configured_chartml("kyomi", false, None, None, &[]).expect("chartml");
        chartml.resolver().register_provider(
            "mcp",
            Arc::new(KyomiMcpProvider::with_querier(failures.clone(), server)),
        );
        (chartml, failures)
    }

    const CHART: &str = r#"
type: chart
version: 1
data:
  mcp: trakkt
  tool: list_issues
  arguments: { state: open, limit: 5 }
  result: { format: records, path: issues }
visualize:
  type: table
"#;

    const JOINED: &str = r#"
type: chart
version: 1
data:
  first:
    mcp: trakkt
    tool: first
    result: { format: records }
  second:
    mcp: other
    tool: second
    result: { format: records }
transform:
  sql: SELECT first.n FROM first JOIN second ON first.n = second.n
visualize:
  type: table
"#;

    /// The text the chart's tile shows, if fetching `yaml` fails.
    async fn tile(chartml: &chartml_leptos::ChartMLRef, yaml: &str) -> Option<String> {
        chartml
            .fetch(yaml, &RenderOptions::default())
            .await
            .err()
            .map(|error| error.to_string())
    }

    #[tokio::test]
    async fn the_source_is_sent_as_it_is_written() {
        let server = Server::answering("list_issues", vec![Ok(())]);
        let (chartml, _) = chart(server.clone());
        assert_eq!(tile(&chartml, CHART).await, None);
        assert_eq!(
            *server.asked.lock().expect("lock"),
            vec![json!({
                "connection": "trakkt",
                "tool": "list_issues",
                "arguments": { "state": "open", "limit": 5 },
                "result": { "format": "records", "path": "issues" },
            })]
        );
    }

    /// The browser substitutes dashboard parameters into the whole block
    /// before ChartML reads it, so arguments take them as queries do.
    #[tokio::test]
    async fn dashboard_parameters_reach_the_arguments() {
        let server = Server::answering("list_issues", vec![Ok(())]);
        let (chartml, _) = chart(server.clone());
        let yaml = CHART.replace("state: open", "state: '{{state}}'");
        let params = HashMap::from([("state".to_string(), "closed".to_string())]);
        assert_eq!(tile(&chartml, &substitute_params(&yaml, &params)).await, None);
        assert_eq!(
            server.asked.lock().expect("lock")[0]["arguments"],
            json!({ "state": "closed", "limit": 5 })
        );
    }

    #[tokio::test]
    async fn every_built_chart_has_the_mcp_provider() {
        let (chartml, _) = configured_chartml("kyomi", false, None, None, &[]).expect("chartml");
        let shown = tile(&chartml, CHART).await.expect("native builds cannot fetch");
        assert!(shown.contains("MCP data is only fetched in the browser"), "{shown}");
    }

    /// The `error` texts and `can_sign_in` of `POST /api/v1/mcp-data`, one per
    /// code; `apps/server/tests/contract_mcp_data.rs` pins the route's side.
    const FAILURES: [(&str, bool); 13] = [
        ("No MCP connection named trakkt", false),
        ("Sign in to Trakkt", true),
        ("An admin must sign in to Trakkt", false),
        ("Sign in to Trakkt again", true),
        ("An admin must sign in to Trakkt again", false),
        ("The server has no tool named list_issues", false),
        ("The argument limit cannot be sent to this server: it must be text, true or false, or a whole number from -(2^53-1) to 2^53-1", false),
        ("The server answered with an error: boom", false),
        ("The result is not tabular: no content", false),
        ("The result has no rows at `issues`", false),
        ("The result has more than 5000 rows", false),
        ("Trakkt did not answer", false),
        ("The MCP call failed inside Kyomi", false),
    ];

    /// What Kyomi's tile is drawn from when ChartML draws this chart's failure.
    async fn failure_shown(
        chartml: &chartml_leptos::ChartMLRef,
        failures: &McpFailures,
        yaml: &str,
    ) -> Option<McpQueryError> {
        failures.behind(&tile(chartml, yaml).await.expect("the chart fails"))
    }

    #[tokio::test]
    async fn each_failure_of_the_route_is_the_message_of_the_tile() {
        for (message, can_sign_in) in FAILURES {
            let server = Server::answering("list_issues", vec![refusal(message, can_sign_in)]);
            let (chartml, failures) = chart(server);
            let shown = failure_shown(&chartml, &failures, CHART).await;
            assert_eq!(
                shown,
                Some(McpQueryError {
                    message: message.to_string(),
                    sign_in_to: can_sign_in.then(|| "trakkt".to_string()),
                })
            );
        }
    }

    #[test]
    fn the_tile_says_the_message_alone_and_links_only_a_sign_in() {
        Owner::new().with(|| {
            for (message, can_sign_in) in FAILURES {
                let error = McpQueryError {
                    message: message.to_string(),
                    sign_in_to: can_sign_in.then(|| "trakkt".to_string()),
                };
                let retry = Callback::new(|()| {});
                let html = view! { <McpFailureTile error=error on_retry=retry /> }.to_html();
                let said = html
                    .split_once("<p>")
                    .and_then(|(_, rest)| rest.split_once("</p>"))
                    .expect("a message")
                    .0;
                assert_eq!(said, message);
                assert!(html.contains("Retry"), "{html}");
                assert_eq!(
                    html.contains(r#"href="/settings/mcp?open=trakkt""#),
                    can_sign_in,
                    "{html}"
                );
            }
        });
    }

    #[tokio::test]
    async fn a_failure_of_a_named_source_is_the_one_that_is_shown() {
        for (slow, shown) in [("first", "Sign in to other"), ("second", "first failed")] {
            let server = Server {
                slow: vec![slow],
                ..Server::default()
            };
            server.set("first", vec![refusal("first failed", false)]);
            server.set("second", vec![refusal("Sign in to other", true)]);
            let (chartml, failures) = chart(Arc::new(server));
            let error = failure_shown(&chartml, &failures, JOINED).await;
            assert_eq!(error.expect("an mcp failure").message, shown);
        }
    }

    /// Two sources with the same block make one request, and the source that
    /// ChartML names is the one the failure is recorded under.
    #[tokio::test]
    async fn two_identical_sources_show_their_one_failure() {
        let server = Server::answering("first", vec![refusal("Sign in to Trakkt", true)]);
        let (chartml, failures) = chart(server.clone());
        let yaml = JOINED
            .replace("mcp: other", "mcp: trakkt")
            .replace("tool: second", "tool: first");
        let shown = failure_shown(&chartml, &failures, &yaml).await;
        assert_eq!(shown.expect("an mcp failure").message, "Sign in to Trakkt");
        assert_eq!(server.asked.lock().expect("lock").len(), 1);
    }

    /// What the chart draws in place of ChartML's tile for this failure text,
    /// as HTML. `None` keeps ChartML's.
    fn drawn(failures: &McpFailures, message: &str) -> Option<String> {
        Owner::new().with(|| {
            let error = ChartError {
                message: message.to_string(),
                retry: Callback::new(|()| {}),
            };
            mcp_error_view(failures.clone())(error).map(|view| view.to_html())
        })
    }

    #[tokio::test]
    async fn an_mcp_failure_is_drawn_as_kyomis_tile() {
        let server = Server::answering("list_issues", vec![refusal("Sign in to Trakkt", true)]);
        let (chartml, failures) = chart(server);
        let message = tile(&chartml, CHART).await.expect("the chart fails");
        let html = drawn(&failures, &message).expect("Kyomi's tile");
        assert!(html.contains(r#"role="alert""#), "{html}");
        assert!(html.contains("<p>Sign in to Trakkt</p>"), "{html}");
    }

    /// A database source that fails keeps ChartML's tile.
    #[tokio::test]
    async fn a_database_failure_keeps_chartmls_tile() {
        let server = Server::answering("list_issues", vec![refusal("Sign in to Trakkt", true)]);
        let (chartml, failures) = chart(server);
        chartml.resolver().register_provider("datasource", Arc::new(DeniedDatabase));
        let yaml = "type: chart\nversion: 1\ndata:\n  datasource: warehouse\n  query: SELECT 1\nvisualize:\n  type: table\n";
        assert!(tile(&chartml, CHART).await.is_some(), "an mcp failure came first");
        let message = tile(&chartml, yaml).await.expect("the query fails");
        assert!(message.contains("Sign in to Trakkt"), "{message}");
        assert_eq!(drawn(&failures, &message), None);
    }

    /// A transform that fails over `mcp` sources that answered keeps ChartML's
    /// tile.
    #[tokio::test]
    async fn a_transform_failure_keeps_chartmls_tile() {
        let server = Server::default();
        server.set("first", vec![Ok(())]);
        server.set("second", vec![Ok(())]);
        let (chartml, failures) = chart(Arc::new(server));
        let yaml = JOINED.replace("SELECT first.n", "SELECT first.missing");
        let message = chartml
            .render_to_svg_async(&yaml, &RenderOptions::default())
            .await
            .expect_err("the transform fails")
            .to_string();
        assert!(message.contains("missing"), "{message}");
        assert_eq!(drawn(&failures, &message), None);
    }

    /// The same words from anywhere but the `mcp` source keep ChartML's tile.
    #[tokio::test]
    async fn only_the_recorded_text_is_an_mcp_failure() {
        let server = Server::answering(
            "list_issues",
            vec![refusal("Sign in to Trakkt", true)],
        );
        let (chartml, failures) = chart(server);
        assert!(failure_shown(&chartml, &failures, CHART).await.is_some());
        for text in [
            "Data error: source 'source' fetch failed: query failed: Sign in to Trakkt",
            "Data error: source 'other' fetch failed: Data error: Sign in to Trakkt",
            "Data error: SQL stage error: Sign in to Trakkt",
            "No category values found",
        ] {
            assert_eq!(failures.behind(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn two_charts_with_the_same_source_each_have_their_failure() {
        let server = Server::answering(
            "list_issues",
            vec![
                refusal("Sign in to Trakkt", true),
                refusal("Sign in to Trakkt", true),
            ],
        );
        let (one, one_failures) = chart(server.clone());
        let (two, two_failures) = chart(server);
        let (first, second) = tokio::join!(
            failure_shown(&one, &one_failures, CHART),
            failure_shown(&two, &two_failures, CHART)
        );
        assert!(first.is_some() && second.is_some());
    }

}
