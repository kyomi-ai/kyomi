// SPDX-License-Identifier: AGPL-3.0-or-later

//! The ChartML provider for `mcp` sources: it posts the source's connection,
//! tool, arguments and `result:` block to `POST /api/v1/mcp-data` and reads the
//! table back as Arrow IPC.
//!
//! [`configured_chartml`](crate::chartml_provider::configured_chartml) registers
//! one on every ChartML instance it builds, which is one per chart. ChartML
//! draws a failure as a tile of plain text, so the provider also records
//! whether the failure is a sign-in the viewer can do, and
//! [`McpSignInLink`] draws the link under that chart.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use chartml_core::data::DataTable;
use chartml_core::{DataSourceProvider, FetchError, FetchRequest, FetchResult};
use leptos::prelude::*;
use serde_json::{Value, json};

/// Where a viewer goes to sign in to an MCP connection.
pub(crate) const MCP_SIGN_IN_HREF: &str = "/settings";

/// Why `POST /api/v1/mcp-data` gave no table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpQueryError {
    /// The text of the chart's tile.
    pub message: String,
    /// The viewer can put this right by signing in themselves.
    pub can_sign_in: bool,
}

/// The failure a refusal of `POST /api/v1/mcp-data` carries: its message, and
/// whether its `{ error, code }` body says the viewer can sign in.
pub fn mcp_refusal(message: String, body: Option<&Value>) -> McpQueryError {
    McpQueryError {
        message,
        can_sign_in: body.and_then(|body| body.get("can_sign_in")) == Some(&Value::Bool(true)),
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
                can_sign_in: false,
            })
        }
    }
}

/// Whether one chart's latest failure is a sign-in its viewer can do.
#[derive(Clone, Debug, Default)]
pub struct McpSignIn {
    needed: ArcRwSignal<bool>,
    /// The times the chart has been drawn or set up anew. A cache hit draws it
    /// without a fetch, and fetches from before that are superseded too.
    drawn: Arc<AtomicU64>,
}

impl McpSignIn {
    pub fn needed(&self) -> bool {
        self.needed.try_get().unwrap_or(false)
    }

    pub fn needed_untracked(&self) -> bool {
        self.needed.try_get_untracked().unwrap_or(false)
    }

    /// The chart was drawn, or is about to be set up anew: nothing that failed
    /// before this is shown any more.
    pub(crate) fn settle(&self) {
        self.drawn.fetch_add(1, Ordering::SeqCst);
        self.set(false);
    }

    fn drawn(&self) -> u64 {
        self.drawn.load(Ordering::SeqCst)
    }

    fn set(&self, needed: bool) {
        if self.needed.try_get_untracked() != Some(needed) {
            self.needed.try_set(needed);
        }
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
    sign_in: McpSignIn,
    /// The fetches started so far for each source name. A refresh or a new
    /// preview can start a source again while its last fetch is in flight.
    fetches: Mutex<HashMap<Option<String>, u64>>,
}

impl KyomiMcpProvider {
    pub fn new(sign_in: McpSignIn) -> Self {
        Self::with_querier(sign_in, Arc::new(HttpMcpQuerier))
    }

    pub fn with_querier(sign_in: McpSignIn, querier: Arc<dyn McpQuerier>) -> Self {
        Self {
            querier,
            sign_in,
            fetches: Mutex::default(),
        }
    }

    fn fetches(&self) -> std::sync::MutexGuard<'_, HashMap<Option<String>, u64>> {
        self.fetches.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl DataSourceProvider for KyomiMcpProvider {
    async fn fetch(&self, request: FetchRequest) -> Result<FetchResult, FetchError> {
        let body = request_body(&request)?;
        // ChartML starts every source of a chart before any can fail, and
        // shows the first failure. Clearing on each start therefore leaves the
        // answer of the failure that is shown.
        self.sign_in.set(false);
        let fetch = {
            let mut fetches = self.fetches();
            let count = fetches.entry(request.source_name.clone()).or_default();
            *count += 1;
            *count
        };
        let drawn = self.sign_in.drawn();
        let data = self.querier.query(body).await.map_err(|error| {
            // ChartML drops the answer of a superseded fetch, so the link does
            // not follow it either.
            if self.fetches().get(&request.source_name) == Some(&fetch)
                && self.sign_in.drawn() == drawn
            {
                self.sign_in.set(error.can_sign_in);
            }
            FetchError::Other(error.message)
        })?;

        let mut metadata = HashMap::new();
        metadata.insert("rows_returned".to_string(), Value::from(data.num_rows()));
        #[cfg(target_arch = "wasm32")]
        metadata.insert("fetched_at_ms".to_string(), Value::from(js_sys::Date::now()));
        Ok(FetchResult { data, metadata })
    }
}

/// The line under a chart whose viewer has to sign in.
#[component]
pub fn McpSignInLink(sign_in: McpSignIn) -> impl IntoView {
    let needed = move || sign_in.needed();
    view! {
        <Show when=needed>
            <p class="px-3 pb-2 text-sm">
                <a href=MCP_SIGN_IN_HREF class="text-primary hover:underline">
                    "Open settings"
                </a>
            </p>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use chartml_core::RenderOptions;

    use super::*;
    use crate::chartml_provider::configured_chartml;
    use crate::components::dashboard::markdown_renderer::substitute_params;

    type Answer = Result<(), McpQueryError>;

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
            self.asked.lock().expect("lock").push(body);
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
            answer.map(|()| {
                let row = [("n".to_string(), json!(1))].into_iter().collect();
                DataTable::from_rows(&[row]).expect("table")
            })
        }
    }

    fn refusal(message: &str, can_sign_in: bool) -> Answer {
        let body = json!({ "error": message, "can_sign_in": can_sign_in });
        Err(mcp_refusal(message.to_string(), Some(&body)))
    }

    /// One chart as the page builds it, with `server` in the browser's place.
    fn chart(server: Arc<Server>) -> (chartml_leptos::ChartMLRef, McpSignIn) {
        let (chartml, sign_in) =
            configured_chartml("kyomi", false, None, &[]).expect("chartml");
        chartml.resolver().register_provider(
            "mcp",
            Arc::new(KyomiMcpProvider::with_querier(sign_in.clone(), server)),
        );
        (chartml, sign_in)
    }

    /// Answers each request when the test releases it, in any order.
    #[derive(Default)]
    struct Held {
        asked: Mutex<Vec<tokio::sync::oneshot::Sender<Answer>>>,
    }

    #[async_trait]
    impl McpQuerier for Held {
        async fn query(&self, _body: Value) -> Result<DataTable, McpQueryError> {
            let (release, released) = tokio::sync::oneshot::channel();
            self.asked.lock().expect("lock").push(release);
            released.await.expect("released").map(|()| {
                let row = [("n".to_string(), json!(1))].into_iter().collect();
                DataTable::from_rows(&[row]).expect("table")
            })
        }
    }

    fn request() -> FetchRequest {
        let spec = serde_json::from_value(json!({
            "mcp": "trakkt",
            "tool": "list_issues",
            "result": { "format": "records" },
        }))
        .expect("spec");
        FetchRequest {
            source_name: None,
            spec,
            cache: None,
            headers: HashMap::new(),
            namespace: None,
            cancel_token: None,
        }
    }

    /// Starts two fetches of one source, answers the newer first and the
    /// superseded one last, and returns whether the link is then shown.
    async fn answered_out_of_order(newer: Answer, superseded: Answer) -> bool {
        let server = Arc::new(Held::default());
        let sign_in = McpSignIn::default();
        let provider = Arc::new(KyomiMcpProvider::with_querier(sign_in.clone(), server.clone()));
        let start = || {
            let provider = provider.clone();
            tokio::spawn(async move {
                let _ = provider.fetch(request()).await;
            })
        };

        let first = start();
        tokio::task::yield_now().await;
        let second = start();
        tokio::task::yield_now().await;
        let mut asked = std::mem::take(&mut *server.asked.lock().expect("lock"));
        let release_second = asked.pop().expect("second request");
        let release_first = asked.pop().expect("first request");
        assert!(release_second.send(newer).is_ok());
        second.await.expect("second");
        assert!(release_first.send(superseded).is_ok());
        first.await.expect("first");
        sign_in.needed_untracked()
    }

    /// A cache hit redraws the chart without asking the provider again.
    #[tokio::test]
    async fn a_fetch_older_than_the_drawn_chart_does_not_bring_the_link_back() {
        let server = Arc::new(Held::default());
        let sign_in = McpSignIn::default();
        let provider = KyomiMcpProvider::with_querier(sign_in.clone(), server.clone());
        let slow = provider.fetch(request());
        let drawn = async {
            tokio::task::yield_now().await;
            // What the chart's `on_refreshed` does.
            sign_in.settle();
            let release = server.asked.lock().expect("lock").pop().expect("request");
            assert!(release.send(refusal("Sign in to trakkt", true)).is_ok());
        };
        let (result, ()) = tokio::join!(slow, drawn);
        assert!(result.is_err());
        assert!(!sign_in.needed_untracked());
    }

    #[tokio::test]
    async fn a_superseded_fetch_does_not_change_the_link() {
        let sign_in_needed = refusal("Sign in to trakkt", true);
        assert!(!answered_out_of_order(Ok(()), sign_in_needed.clone()).await);
        let unavailable = refusal("trakkt is unavailable", false);
        assert!(answered_out_of_order(sign_in_needed, unavailable).await);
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
        let (chartml, sign_in) = chart(server.clone());
        assert_eq!(tile(&chartml, CHART).await, None);
        assert!(!sign_in.needed_untracked());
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
        let (chartml, _) = configured_chartml("kyomi", false, None, &[]).expect("chartml");
        let shown = tile(&chartml, CHART).await.expect("native builds cannot fetch");
        assert!(shown.contains("MCP data is only fetched in the browser"), "{shown}");
    }

    /// The `error` texts and `can_sign_in` of `POST /api/v1/mcp-data`, one per
    /// code; `apps/server/tests/contract_mcp_data.rs` pins the route's side.
    #[tokio::test]
    async fn each_failure_is_the_tile_text_and_only_a_sign_in_is_linked() {
        let failures = [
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
        for (message, can_sign_in) in failures {
            let server = Server::answering("list_issues", vec![refusal(message, can_sign_in)]);
            let (chartml, sign_in) = chart(server);
            let shown = tile(&chartml, CHART).await.expect("the chart fails");
            assert!(shown.ends_with(message), "{shown}");
            assert_eq!(sign_in.needed_untracked(), can_sign_in, "{message}");
        }
    }

    #[tokio::test]
    async fn a_retry_that_succeeds_or_fails_otherwise_removes_the_link() {
        for second in [Ok(()), refusal("Trakkt is unavailable", false)] {
            let server = Server::answering(
                "list_issues",
                vec![refusal("Sign in to Trakkt", true), second],
            );
            let (chartml, sign_in) = chart(server);
            assert!(tile(&chartml, CHART).await.is_some());
            assert!(sign_in.needed_untracked());
            tile(&chartml, CHART).await;
            assert!(!sign_in.needed_untracked());
        }
    }

    #[tokio::test]
    async fn two_charts_with_the_same_source_are_both_linked() {
        let server = Server::answering(
            "list_issues",
            vec![
                refusal("Sign in to Trakkt", true),
                refusal("Sign in to Trakkt", true),
            ],
        );
        let (one, one_sign_in) = chart(server.clone());
        let (two, two_sign_in) = chart(server);
        let (first, second) = tokio::join!(tile(&one, CHART), tile(&two, CHART));
        assert!(first.is_some() && second.is_some());
        assert!(one_sign_in.needed_untracked() && two_sign_in.needed_untracked());
    }

    #[tokio::test]
    async fn in_a_join_the_link_belongs_to_the_failure_that_is_shown() {
        for (slow, shown, linked) in [
            ("first", "Sign in to other", true),
            ("second", "first failed", false),
        ] {
            let server = Server {
                slow: vec![slow],
                ..Server::default()
            };
            server.set("first", vec![refusal("first failed", false)]);
            server.set("second", vec![refusal("Sign in to other", true)]);
            let (chartml, sign_in) = chart(Arc::new(server));
            let tile = tile(&chartml, JOINED).await.expect("the chart fails");
            assert!(tile.ends_with(shown), "{tile}");
            assert_eq!(sign_in.needed_untracked(), linked, "{tile}");
        }
    }

    #[test]
    fn the_link_is_drawn_only_while_a_sign_in_is_needed() {
        let owner = Owner::new();
        owner.with(|| {
            let sign_in = McpSignIn::default();
            let html = || view! { <McpSignInLink sign_in=sign_in.clone() /> }.to_html();
            assert!(!html().contains("<a "), "{}", html());
            sign_in.set(true);
            assert!(html().contains(r#"href="/settings""#), "{}", html());
        });
    }
}
