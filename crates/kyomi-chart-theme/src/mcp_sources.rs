// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a chart's `mcp` sources say, for the chart info views of the dashboard
//! and the MCP chart app.

use serde_json::Value;

/// One `mcp` source of a chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSourceInfo {
    /// The key of a named source; `None` for a chart's only source.
    pub name: Option<String>,
    pub connection: String,
    pub tool: String,
    /// The arguments as indented JSON; `{}` when the source gives none.
    pub arguments: String,
}

fn source_info(name: Option<&str>, source: &Value) -> Option<McpSourceInfo> {
    // `mcp` naming a connection marks a source; a named source merely called
    // `mcp` holds an object.
    let connection = source.get("mcp")?.as_str()?;
    let no_arguments = Value::Object(serde_json::Map::new());
    let arguments = source.get("arguments").unwrap_or(&no_arguments);
    Some(McpSourceInfo {
        name: name.map(str::to_string),
        connection: connection.to_string(),
        tool: source
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        arguments: format!("{arguments:#}"),
    })
}

/// The `mcp` sources of a chart spec's `data` block, in the order written.
/// Empty for a chart that reads nothing from MCP.
pub fn mcp_source_info(spec: &Value) -> Vec<McpSourceInfo> {
    let Some(data) = spec.get("data") else {
        return Vec::new();
    };
    if let Some(single) = source_info(None, data) {
        return vec![single];
    }
    data.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, source)| source_info(Some(name), source))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_single_source_and_each_named_source_are_described() {
        let single = json!({ "data": {
            "mcp": "trakkt", "tool": "list_issues", "arguments": { "state": "open" },
        }});
        assert_eq!(
            mcp_source_info(&single),
            vec![McpSourceInfo {
                name: None,
                connection: "trakkt".into(),
                tool: "list_issues".into(),
                arguments: "{\n  \"state\": \"open\"\n}".into(),
            }]
        );
        let joined = json!({ "data": {
            "issues": { "mcp": "trakkt", "tool": "list_issues" },
            "teams": { "datasource": "db", "query": "SELECT 1" },
            "mcp": { "mcp": "other", "tool": "list" },
        }});
        let described = mcp_source_info(&joined);
        assert_eq!(
            described.iter().map(|s| s.name.as_deref()).collect::<Vec<_>>(),
            [Some("issues"), Some("mcp")]
        );
        assert_eq!(described[0].arguments, "{}");
    }

    #[test]
    fn a_chart_without_mcp_has_none() {
        for spec in [
            json!({}),
            json!({ "data": "issues" }),
            json!({ "data": { "datasource": "db", "query": "SELECT 1" } }),
            json!({ "data": { "rows": [{ "mcp": "not a source" }] } }),
        ] {
            assert_eq!(mcp_source_info(&spec), Vec::new(), "{spec}");
        }
    }
}
