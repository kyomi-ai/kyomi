// SPDX-License-Identifier: AGPL-3.0-or-later

//! OpenCode runs Kyomi MCP tools inside its code-mode `execute` tool. The
//! thinking panel names the Kyomi tools it invoked so the timeline shows the
//! same tools a native chat would.

use super::super::*;
use serde_json::json;

#[test]
fn a_code_mode_call_names_the_kyomi_tools_it_invokes() {
    let html = render_tool_schema(json!({
        "tool": "execute",
        "input": {"code": "const ds = await tools.kyomi.list_datasources();\nreturn ds;"},
        "output": {"datasources": []}
    }))
    .to_html();
    assert!(html.contains("Kyomi tools called:"), "{html}");
    assert!(html.contains("list_datasources"), "{html}");
    assert!(html.contains("Show code"), "{html}");
}

#[test]
fn several_kyomi_tool_calls_are_deduplicated_in_order() {
    let html = render_tool_schema(json!({
        "tool": "execute",
        "input": {"code": "await tools.kyomi.browse_catalog({});\nawait tools.kyomi.query_datasource({});\nawait tools.kyomi.browse_catalog({});"},
        "output": {}
    }))
    .to_html();
    let first = html.find("browse_catalog").expect("first tool listed");
    let second = html.find("query_datasource").expect("second tool listed");
    assert!(first < second, "{html}");
    assert_eq!(html.matches("query_datasource").count(), 2, "one chip plus the code block: {html}");
}

#[test]
fn code_that_mentions_no_known_kyomi_tool_stays_generic() {
    for code in [
        "const results = await tools.search({ query: \"datasources\", namespace: \"kyomi\" });",
        "await tools.kyomi.not_a_real_tool({});",
    ] {
        let html = render_tool_schema(json!({
            "tool": "execute",
            "input": {"code": code},
            "output": []
        }))
        .to_html();
        assert!(!html.contains("Kyomi tools called:"), "{html}");
        assert!(html.contains("execute"), "{html}");
    }
}
