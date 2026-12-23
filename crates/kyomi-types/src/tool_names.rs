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
    ("list_mcp_tools", "Listing MCP tools"),
    ("call_mcp_tool", "Calling an MCP tool"),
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

/// What a chat's timeline calls one tool call: the friendly name, and for the
/// MCP tools the connection and remote tool the call names.
pub fn tool_label(tool_name: &str, input: &serde_json::Value) -> String {
    let friendly = get_friendly_name(tool_name);
    let text = |key: &str| input.get(key).and_then(serde_json::Value::as_str);
    let target = match tool_name {
        "list_mcp_tools" => text("connection").map(str::to_string),
        "call_mcp_tool" => text("connection")
            .zip(text("tool"))
            .map(|(connection, tool)| format!("{connection} / {tool}")),
        _ => None,
    };
    match target {
        Some(target) => format!("{friendly}: {target}"),
        None => friendly.to_string(),
    }
}

/// Known Kyomi tools invoked as `tools.kyomi.<name>(...)` inside a code-mode
/// tool call's program, in first-seen order and deduplicated. Unknown names
/// are ignored so only real Kyomi tools are reported.
pub fn kyomi_tools_in_code(code: &str) -> Vec<&'static str> {
    let mut tools = Vec::new();
    for (name, _) in kyomi_calls_in_code(code) {
        if !tools.contains(&name) {
            tools.push(name);
        }
    }
    tools
}

/// [`tool_label`] for each Kyomi call in a code-mode program, in first-seen
/// order and deduplicated. An MCP call names its connection and tool only when
/// the program writes them as literal text.
pub fn kyomi_labels_in_code(code: &str) -> Vec<String> {
    let mut labels = Vec::new();
    for (name, after) in kyomi_calls_in_code(code) {
        let label = tool_label(name, &literal_arguments(after));
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// Each known tool called in `code`, with the program text after its name.
fn kyomi_calls_in_code(code: &str) -> Vec<(&'static str, &str)> {
    let mut calls = Vec::new();
    let mut rest = code;
    while let Some(index) = rest.find("tools.kyomi.") {
        rest = &rest[index + "tools.kyomi.".len()..];
        let len = rest
            .as_bytes()
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
            .count();
        let candidate = &rest[..len];
        rest = &rest[len..];
        if let Some((name, _)) = TOOL_FRIENDLY_NAMES
            .iter()
            .find(|(tool, _)| *tool == candidate)
        {
            calls.push((*name, rest));
        }
    }
    calls
}

#[derive(PartialEq)]
enum Token {
    /// A quoted string with nothing interpolated into it.
    Text(String),
    Word(String),
    Mark(char),
}

/// The next token of a program, and the text after it.
fn token(code: &str) -> Option<(Token, &str)> {
    let code = code.trim_start();
    let first = code.chars().next()?;
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    if matches!(first, '"' | '\'' | '`') {
        let mut value = String::new();
        let mut characters = code[1..].char_indices();
        while let Some((index, c)) = characters.next() {
            if c == first {
                let after = &code[index + 2..];
                let computed = first == '`' && value.contains("${");
                let token = if computed { Token::Mark(first) } else { Token::Text(value) };
                return Some((token, after));
            }
            if c == '\\' {
                value.extend(characters.next().map(|(_, escaped)| escaped));
            } else {
                value.push(c);
            }
        }
        None
    } else if word(first) {
        let end = code.find(|c| !word(c)).unwrap_or(code.len());
        Some((Token::Word(code[..end].to_string()), &code[end..]))
    } else {
        Some((Token::Mark(first), &code[first.len_utf8()..]))
    }
}

/// The literal `connection` and `tool` of the object a call is given.
fn literal_arguments(mut code: &str) -> serde_json::Value {
    let mut found = serde_json::Map::new();
    for mark in ['(', '{'] {
        match token(code) {
            Some((Token::Mark(next), after)) if next == mark => code = after,
            _ => return found.into(),
        }
    }
    let mut depth = 1;
    // Whether the next token starts a property of the outer object.
    let mut property = true;
    while depth > 0
        && let Some((next, after)) = token(code)
    {
        code = after;
        let starts_property = std::mem::take(&mut property);
        match next {
            Token::Mark('{' | '[' | '(') => depth += 1,
            Token::Mark('}' | ']' | ')') => depth -= 1,
            Token::Mark(',') => property = depth == 1,
            Token::Text(key) | Token::Word(key)
                if starts_property && matches!(key.as_str(), "connection" | "tool") =>
            {
                if let Some((Token::Mark(':'), value)) = token(code)
                    && let Some((Token::Text(value), end)) = token(value)
                    && let Some((Token::Mark(',' | '}'), _)) = token(end)
                {
                    found.insert(key, value.into());
                }
            }
            _ => {}
        }
    }
    found.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_mode_mcp_call_is_labelled_from_its_literal_arguments() {
        assert_eq!(
            kyomi_labels_in_code(
                "const a = await tools.kyomi.call_mcp_tool({connection: \"tracker\", \
                 arguments: {tool: \"other\"}, 'tool': 'list_issues'});\n\
                 await tools.kyomi.call_mcp_tool({\"connection\":\"tracker\",\"tool\":\"get_issue\"});\n\
                 await tools.kyomi.list_mcp_tools({ connection: `tracker` });\n\
                 await tools.kyomi.query_datasource({sql: \"}\"})"
            ),
            [
                "Calling an MCP tool: tracker / list_issues",
                "Calling an MCP tool: tracker / get_issue",
                "Listing MCP tools: tracker",
                "Querying your data",
            ]
        );
        // A name the program computes is not guessed.
        for code in [
            "tools.kyomi.call_mcp_tool({connection, tool: \"x\"})",
            "tools.kyomi.call_mcp_tool({connection: \"a\" + b, tool: \"x\"})",
            "tools.kyomi.call_mcp_tool({connection: \"a\", tool: `${name}`})",
            "tools.kyomi.call_mcp_tool(request)",
        ] {
            assert_eq!(kyomi_labels_in_code(code), ["Calling an MCP tool"], "{code}");
        }
    }

    #[test]
    fn an_mcp_call_is_labelled_with_its_connection_and_tool() {
        let call = serde_json::json!({"connection": "tracker", "tool": "list_issues"});
        assert_eq!(
            tool_label("call_mcp_tool", &call),
            "Calling an MCP tool: tracker / list_issues"
        );
        assert_eq!(tool_label("list_mcp_tools", &call), "Listing MCP tools: tracker");
        assert_eq!(
            tool_label("list_mcp_tools", &serde_json::json!({})),
            "Listing MCP tools"
        );
        assert_eq!(tool_label("query_datasource", &call), "Querying your data");
    }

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
