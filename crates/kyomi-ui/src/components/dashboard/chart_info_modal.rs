// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chart info modal — displays datasource, optional SQL query, and full
//! ChartML YAML source, matching React's ChartInfoModal component exactly.

use kyomi_chart_theme::{McpSourceInfo, mcp_source_info};
use leptos::prelude::*;
use crate::components::modal::{Modal, ModalSize};
use crate::components::dashboard::highlighted_code_block::HighlightedCodeBlock;

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Extract the datasource name from a raw ChartML YAML string.
///
/// Matches React: `spec.data?.datasource || spec.data?.source || 'Not specified'`
fn extract_datasource(yaml: &str) -> String {
    serde_yaml::from_str::<serde_yaml::Value>(yaml)
        .ok()
        .and_then(|v| {
            let data = v.get("data")?;
            data.get("datasource")
                .or_else(|| data.get("source"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "Not specified".to_string())
}

/// Extract the SQL query from a raw ChartML YAML string, if present.
///
/// Matches React: `spec.data?.query || null`
fn extract_query(yaml: &str) -> Option<String> {
    serde_yaml::from_str::<serde_yaml::Value>(yaml)
        .ok()
        .and_then(|v| {
            v.get("data")
                .and_then(|d| d.get("query"))
                .and_then(|q| q.as_str())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

/// The `mcp` sources of a raw ChartML YAML string.
fn extract_mcp_sources(yaml: &str) -> Vec<McpSourceInfo> {
    serde_yaml::from_str::<serde_json::Value>(yaml)
        .map(|spec| mcp_source_info(&spec))
        .unwrap_or_default()
}

/// One labelled value of the modal.
#[component]
fn InfoValue(label: &'static str, value: String) -> impl IntoView {
    view! {
        <div>
            <span class="text-sm font-medium text-foreground">{label}</span>
            <p class="mt-1 text-sm text-muted-foreground font-mono bg-muted px-3 py-2 rounded-md whitespace-pre-wrap break-words">
                {value}
            </p>
        </div>
    }
}

/// Where an MCP source reads from, in place of a datasource and its SQL.
#[component]
fn McpSourceDetails(source: McpSourceInfo) -> impl IntoView {
    view! {
        <div class="space-y-3">
            {source.name.map(|name| view! {
                <p class="text-sm font-medium text-foreground font-mono">{name}</p>
            })}
            <InfoValue label="Connection" value=source.connection />
            <InfoValue label="Tool" value=source.tool />
            <InfoValue label="Arguments" value=source.arguments />
        </div>
    }
}

// ─── Component ───────────────────────────────────────────────────────────────

/// Modal that displays chart source information.
///
/// Shows datasource, optional SQL query, and full ChartML YAML source —
/// matching React's `ChartInfoModal` component (title "Chart Info", three
/// sections, no footer close button, no line numbers).
#[component]
pub fn ChartInfoModal(
    /// Whether the modal is open.
    #[prop(into)]
    open: Signal<bool>,
    /// The raw ChartML YAML spec to display (reactive signal).
    #[prop(into)]
    yaml: Signal<String>,
    /// Callback to close the modal.
    on_close: Callback<()>,
) -> impl IntoView {
    let datasource = Memo::new(move |_| extract_datasource(&yaml.get()));
    let query = Memo::new(move |_| extract_query(&yaml.get()));
    let mcp = move || extract_mcp_sources(&yaml.get());

    view! {
        <Modal
            show=open
            on_close=on_close
            title="Chart Info"
            size=ModalSize::Lg
        >
            <div class="space-y-6">
                // An `mcp` chart shows each source's connection, tool and
                // arguments; any other chart its datasource and SQL.
                {move || {
                    let sources = mcp();
                    if sources.is_empty() {
                        view! {
                            // Datasource section
                            // Matches React: <span>Datasource</span> + <p>{datasource}</p>
                            <InfoValue label="Datasource" value=datasource.get() />

                            // SQL Query section — only shown when present
                            // Uses HighlightedCodeBlock for syntax highlighting with arborium
                            {query.get().map(|sql| view! {
                                <HighlightedCodeBlock
                                    code=Signal::stored(sql)
                                    language=Signal::stored("sql".to_string())
                                    label=Signal::stored("SQL Query".to_string())
                                />
                            })}
                        }.into_any()
                    } else {
                        sources
                            .into_iter()
                            .map(|source| view! { <McpSourceDetails source=source /> })
                            .collect_view()
                            .into_any()
                    }
                }}

                // ChartML Source section — always shown
                // Uses HighlightedCodeBlock for YAML syntax highlighting
                <HighlightedCodeBlock
                    code=yaml
                    language=Signal::stored("yaml".to_string())
                    label=Signal::stored("ChartML Source".to_string())
                />
            </div>
        </Modal>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_mcp_chart_names_its_connection_tool_and_arguments() {
        let sources = extract_mcp_sources(
            "data:\n  mcp: trakkt\n  tool: list_issues\n  arguments: { state: open }\n",
        );
        let owner = Owner::new();
        owner.with(|| {
            let html = view! { <McpSourceDetails source=sources[0].clone() /> }.to_html();
            for shown in ["Connection", "trakkt", "Tool", "list_issues", "Arguments", "open"] {
                assert!(html.contains(shown), "{shown}: {html}");
            }
        });
        assert!(extract_mcp_sources("data:\n  datasource: db\n").is_empty());
    }
}
