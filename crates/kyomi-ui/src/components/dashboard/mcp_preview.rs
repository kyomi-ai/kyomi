// SPDX-License-Identifier: AGPL-3.0-or-later

//! The chart builder's preview of a chart that reads from an MCP connection.
//!
//! A tool may write, so only opening the chart and asking again (the Refresh
//! button, or Retry on a failure) call it. The rows of that call are held, as a
//! database preview holds its own, and edits to how the chart is drawn are
//! drawn from them.

use std::cell::RefCell;
use std::rc::Rc;

use chartml_leptos::ChartMLRef;
use serde_yaml::Value;

use crate::chartml_mcp_provider::McpQueryError;

/// Where an MCP chart's preview stands.
#[derive(Clone)]
pub(super) enum McpPreview {
    Running,
    Fetched(Rc<McpRows>),
    /// The tool gave no table.
    Refused(McpQueryError),
    /// Anything else that stopped the preview, such as a database source.
    Failed(String),
}

/// The rows of one run of the preview.
pub(super) struct McpRows {
    /// What of the chart decided these rows.
    inputs: (Option<Value>, Option<Value>),
    /// The `data` block that reads the held rows back.
    data: Value,
    /// Holds the rows, and has no provider to call for more.
    chartml: ChartMLRef,
    /// The spec last drawn from these rows.
    drawn: RefCell<Option<String>>,
}

impl McpRows {
    pub(super) fn chartml(&self) -> ChartMLRef {
        self.chartml.clone()
    }

    /// The spec to draw for `current`, the chart as it is in the builder. Once
    /// its data has been edited the last drawing stays until the next run. Rows
    /// that arrive after such an edit are drawn with the current settings.
    pub(super) fn spec(&self, current: &Value) -> String {
        let mut drawn = self.drawn.borrow_mut();
        match drawn.as_ref() {
            Some(last) if inputs(current) != self.inputs => last.clone(),
            _ => {
                let mut chart = current.clone();
                if let Some(mapping) = chart.as_mapping_mut() {
                    mapping.insert(Value::String("data".to_string()), self.data.clone());
                }
                let spec = super::chart_builder::serialize_ast(&chart);
                *drawn = Some(spec.clone());
                spec
            }
        }
    }
}

fn inputs(chart: &Value) -> (Option<Value>, Option<Value>) {
    (chart.get("data").cloned(), chart.get("params").cloned())
}

/// Run `chart`'s sources once on `live` and hold what they return.
pub(super) async fn run_mcp_preview(
    live: ChartMLRef,
    failures: crate::chartml_mcp_provider::McpFailures,
    chart: Value,
    is_dark: bool,
    components: &[String],
) -> McpPreview {
    let spec = super::chart_builder::serialize_ast(&chart);
    let fetched = match live
        .fetch(&spec, &chartml_core::RenderOptions::default())
        .await
    {
        Ok(fetched) => fetched,
        Err(error) => {
            let text = error.to_string();
            return match failures.behind(&text) {
                Some(refusal) => McpPreview::Refused(refusal),
                None => McpPreview::Failed(text),
            };
        }
    };

    // A chart's one unnamed source comes back under the name `source`; named
    // sources keep theirs, and their block finds the held rows by name.
    let data = match chart.get("data") {
        Some(data) if data.get("mcp").is_some_and(Value::is_string) => {
            Value::String("source".to_string())
        }
        Some(data) => data.clone(),
        None => Value::Null,
    };
    match super::chart_builder::build_remote_chartml(fetched.sources, is_dark, components) {
        Ok(chartml) => McpPreview::Fetched(Rc::new(McpRows {
            inputs: inputs(&chart),
            data,
            chartml: ChartMLRef::new(chartml),
            drawn: RefCell::new(None),
        })),
        Err(error) => McpPreview::Failed(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use chartml_core::data::DataTable;
    use chartml_core::{DataSourceProvider, FetchError, FetchRequest, FetchResult, RenderOptions};
    use serde_json::json;

    use super::*;
    use crate::chartml_mcp_provider::{KyomiMcpProvider, McpQuerier};
    use crate::chartml_provider::configured_chartml;

    /// Counts the calls made of the tool, and refuses them all when told to.
    #[derive(Default)]
    struct Tool {
        calls: Mutex<usize>,
        refuses: bool,
    }

    impl Tool {
        fn calls(&self) -> usize {
            *self.calls.lock().expect("lock")
        }
    }

    #[async_trait]
    impl McpQuerier for Tool {
        async fn query(&self, _body: serde_json::Value) -> Result<DataTable, McpQueryError> {
            *self.calls.lock().expect("lock") += 1;
            if self.refuses {
                return Err(McpQueryError {
                    message: "Sign in to Trakkt".to_string(),
                    sign_in_to: Some("trakkt".to_string()),
                });
            }
            let row = [("n".to_string(), json!(7))].into_iter().collect();
            Ok(DataTable::from_rows(&[row]).expect("table"))
        }
    }

    struct Database;

    #[async_trait]
    impl DataSourceProvider for Database {
        async fn fetch(&self, _request: FetchRequest) -> Result<FetchResult, FetchError> {
            let row = [("n".to_string(), json!(7))].into_iter().collect();
            Ok(FetchResult {
                data: DataTable::from_rows(&[row]).expect("table"),
                metadata: Default::default(),
            })
        }
    }

    const CHART: &str = "type: chart\nversion: 1\ntitle: Open\ndata:\n  mcp: trakkt\n  \
        tool: list_issues\n  arguments: { state: open }\n  result: { format: records }\n\
        visualize:\n  type: table\n";

    const JOINED: &str = "type: chart\nversion: 1\ndata:\n  issues:\n    mcp: trakkt\n    \
        tool: list_issues\n    result: { format: records }\n  teams:\n    datasource: db\n    \
        query: SELECT 7 AS n\ntransform:\n  sql: SELECT issues.n FROM issues JOIN teams ON issues.n = teams.n\n\
        visualize:\n  type: table\n";

    fn chart(yaml: &str) -> Value {
        serde_yaml::from_str(yaml).expect("yaml")
    }

    async fn run(tool: &Arc<Tool>, yaml: &str) -> McpPreview {
        let (live, failures) = configured_chartml("kyomi", false, None, None, &[]).expect("chartml");
        live.resolver().register_provider(
            "mcp",
            Arc::new(KyomiMcpProvider::with_querier(failures.clone(), tool.clone())),
        );
        live.resolver()
            .register_provider("datasource", Arc::new(Database));
        run_mcp_preview(live, failures, chart(yaml), false, &[]).await
    }

    async fn rows(tool: &Arc<Tool>, yaml: &str) -> Rc<McpRows> {
        match run(tool, yaml).await {
            McpPreview::Fetched(rows) => rows,
            McpPreview::Refused(refusal) => panic!("refused: {}", refusal.message),
            McpPreview::Failed(error) => panic!("failed: {error}"),
            McpPreview::Running => panic!("still running"),
        }
    }

    /// Draws what the builder would for `yaml`, and returns the drawing.
    async fn draw(rows: &McpRows, yaml: &str) -> String {
        let spec = rows.spec(&chart(yaml));
        rows.chartml()
            .render_to_svg_async(&spec, &RenderOptions::default())
            .await
            .expect("draws from the held rows")
    }

    async fn type_a_title(rows: &McpRows, yaml: &str) {
        for title in ["I", "Is", "Iss", "Issu", "Issue"] {
            let edited = yaml.replace("title: Open", &format!("title: {title}"));
            assert!(rows.spec(&chart(&edited)).contains(&format!("title: {title}\n")));
            draw(rows, &edited).await;
        }
    }

    #[tokio::test]
    async fn typing_a_title_calls_nothing() {
        let tool = Arc::new(Tool::default());
        let rows = rows(&tool, CHART).await;
        type_a_title(&rows, CHART).await;
        assert_eq!(tool.calls(), 1);
    }

    #[tokio::test]
    async fn typing_a_title_calls_nothing_once_the_cache_has_expired() {
        let yaml = CHART.replace("  tool:", "  cache: { ttl: 1ms }\n  tool:");
        let tool = Arc::new(Tool::default());
        let rows = rows(&tool, &yaml).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        type_a_title(&rows, &yaml).await;
        assert_eq!(tool.calls(), 1);
    }

    #[tokio::test]
    async fn a_refused_run_holds_no_rows_to_draw_or_fetch_again() {
        let tool = Arc::new(Tool {
            refuses: true,
            ..Tool::default()
        });
        match run(&tool, CHART).await {
            McpPreview::Refused(refusal) => assert_eq!(refusal.message, "Sign in to Trakkt"),
            _ => panic!("the refusal is the preview"),
        }
        assert_eq!(tool.calls(), 1);
    }

    #[tokio::test]
    async fn a_chart_type_change_shows_at_once() {
        let tool = Arc::new(Tool::default());
        let rows = rows(&tool, CHART).await;
        let table = draw(&rows, CHART).await;
        let metric = draw(
            &rows,
            &CHART.replace("type: table", "type: metric\n  value: n"),
        )
        .await;
        assert_ne!(table, metric);
        assert_eq!(tool.calls(), 1);
    }

    #[tokio::test]
    async fn a_data_edit_waits_for_the_next_run() {
        let tool = Arc::new(Tool::default());
        let held = rows(&tool, CHART).await;
        let before = held.spec(&chart(CHART));
        let edited = CHART.replace("state: open", "state: closed");
        assert_eq!(held.spec(&chart(&edited)), before);
        // So does a display edit made after it.
        assert_eq!(
            held.spec(&chart(&edited.replace("title: Open", "title: Closed"))),
            before
        );
        assert_eq!(tool.calls(), 1);

        let next = rows(&tool, &edited).await;
        draw(&next, &edited).await;
        assert_eq!(tool.calls(), 2);
    }

    /// The data was edited while the tool ran, so nothing has been drawn from
    /// these rows yet.
    #[tokio::test]
    async fn late_rows_are_drawn_with_the_current_settings() {
        let tool = Arc::new(Tool::default());
        let rows = rows(&tool, CHART).await;
        let edited = CHART
            .replace("state: open", "state: closed")
            .replace("title: Open", "title: Later");
        assert!(rows.spec(&chart(&edited)).contains("title: Later\n"));
        draw(&rows, &edited).await;
        assert_eq!(tool.calls(), 1);
    }

    #[tokio::test]
    async fn a_join_is_redrawn_from_every_held_source() {
        let tool = Arc::new(Tool::default());
        let rows = rows(&tool, JOINED).await;
        let drawn = draw(&rows, JOINED).await;
        assert!(drawn.contains('7'), "{drawn}");
        // A transform runs on the held rows, so editing it is a display edit
        // and it shows at once.
        let edited = JOINED.replace("SELECT issues.n FROM", "SELECT issues.n + 1 AS n FROM");
        let drawn = draw(&rows, &edited).await;
        assert!(drawn.contains('8'), "{drawn}");
        assert_eq!(tool.calls(), 1);
    }
}
