// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi tool display names shared by the chat thinking tracker, the ACP
//! mapper and the tool-schema renderer, plus the parser for Kyomi tools an
//! OpenCode code-mode `execute` call invokes as `tools.kyomi.<name>(...)`.

/// Maps tool names to human-readable labels for UI display.
pub const TOOL_FRIENDLY_NAMES: &[(&str, &str)] = &[
    // Data & queries
    ("browse_catalog", "Browsing catalog"),
    ("search_catalog", "Searching for tables"),
    ("list_datasources", "Listing datasources"),
    ("get_table_info", "Getting table information"),
    ("sample_table", "Sampling table data"),
    ("query_datasource", "Querying your data"),
    ("validate_sql", "Validating SQL"),
    ("estimate_query_cost", "Estimating query costs"),
    ("forecast_data", "Generating forecast"),
    ("get_workspace_info", "Getting workspace info"),
    // Web access (KYO-969)
    ("web_search", "Searching the web"),
    ("web_fetch", "Reading a web page"),
    // Dashboards
    ("search_dashboards", "Searching dashboards"),
    ("get_dashboard_info", "Getting dashboard details"),
    ("create_dashboard", "Creating dashboard"),
    ("modify_dashboard", "Updating dashboard"),
    ("delete_dashboard", "Deleting dashboard"),
    // Charts
    ("get_chartml_spec", "Looking up ChartML spec"),
    ("validate_chartml", "Validating ChartML"),
    ("update_chart", "Updating chart"),
    ("render_chart", "Rendering chart"),
    // Knowledge
    ("search_knowledge", "Searching knowledge base"),
    ("write_knowledge_file", "Writing knowledge file"),
    ("read_knowledge_file", "Reading knowledge file"),
    ("list_knowledge_files", "Browsing knowledge files"),
    ("edit_knowledge_file", "Editing knowledge file"),
    // Watches
    ("create_watch", "Creating watch"),
    ("preview_watch", "Previewing watch"),
    ("update_watch", "Updating watch"),
    ("update_watch_draft", "Drafting watch update"),
    ("search_watches", "Searching watches"),
    ("delete_watch", "Deleting watch"),
    ("get_watch_info", "Getting watch details"),
    ("trigger_watch", "Triggering watch"),
    // Documentation
    ("browse_resources", "Browsing documentation"),
    ("read_resource", "Reading documentation"),
    // Analytics
    ("create_analytics_site", "Creating analytics site"),
    ("list_analytics_sites", "Listing analytics sites"),
    ("update_analytics_site", "Updating analytics site"),
    ("delete_analytics_site", "Deleting analytics site"),
];

/// Look up the friendly display name for a tool.
///
/// Returns a static fallback for unknown tools because we cannot return a
/// dynamically-formatted `&str` from this function.
pub fn get_friendly_name(tool_name: &str) -> &'static str {
    TOOL_FRIENDLY_NAMES
        .iter()
        .find(|(name, _)| *name == tool_name)
        .map(|(_, friendly)| *friendly)
        .unwrap_or("Using tool")
}

/// Known Kyomi tools invoked as `tools.kyomi.<name>(...)` inside a code-mode
/// tool call's program, in first-seen order and deduplicated. Unknown names
/// are ignored so only real Kyomi tools are reported.
pub fn kyomi_tools_in_code(code: &str) -> Vec<&'static str> {
    let mut tools = Vec::new();
    let mut rest = code;
    while let Some(index) = rest.find("tools.kyomi.") {
        rest = &rest[index + "tools.kyomi.".len()..];
        let len = rest
            .as_bytes()
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
            .count();
        let candidate = &rest[..len];
        if let Some((name, _)) = TOOL_FRIENDLY_NAMES
            .iter()
            .find(|(tool, _)| *tool == candidate)
            && !tools.contains(name)
        {
            tools.push(*name);
        }
        rest = &rest[len..];
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_names_are_unique_and_looked_up() {
        let mut names = std::collections::HashSet::new();
        for (name, friendly) in TOOL_FRIENDLY_NAMES {
            assert!(names.insert(name), "duplicate tool name {name}");
            assert!(!friendly.is_empty(), "empty label for {name}");
        }
        assert_eq!(get_friendly_name("query_datasource"), "Querying your data");
        assert_eq!(get_friendly_name("not_a_kyomi_tool"), "Using tool");
    }

    #[test]
    fn code_mode_kyomi_tools_keep_known_names_in_first_seen_order() {
        let code = "await tools.kyomi.browse_catalog({});\nawait tools.kyomi.not_a_tool();\nawait tools.kyomi.query_datasource({});\nawait tools.kyomi.browse_catalog({});";
        assert_eq!(
            kyomi_tools_in_code(code),
            vec!["browse_catalog", "query_datasource"]
        );
        assert!(kyomi_tools_in_code("await tools.search({})").is_empty());
    }
}
