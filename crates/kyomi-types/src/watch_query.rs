// SPDX-License-Identifier: AGPL-3.0-or-later

//! A watch's saved reference queries. Each is either SQL
//! (`comment`, `sql`, `datasource?`) or an MCP tool call
//! (`comment`, `mcp`, `tool`, `arguments?`), stored side by side in one array.

use serde_json::Value;

/// One saved query as it is read. Fields that are absent read as empty.
#[derive(Debug, Clone, PartialEq)]
pub enum SavedQuery<'a> {
    Sql {
        comment: &'a str,
        sql: &'a str,
        datasource: Option<&'a str>,
    },
    Mcp {
        comment: &'a str,
        /// The connection's slug.
        connection: &'a str,
        tool: &'a str,
        arguments: Option<&'a Value>,
    },
}

impl<'a> SavedQuery<'a> {
    /// An entry with an `mcp` key is an MCP call; any other entry is SQL.
    pub fn read(entry: &'a Value) -> Self {
        let text = |key: &str| entry.get(key).and_then(Value::as_str);
        let comment = text("comment").unwrap_or_default();
        if entry.get("mcp").is_some() {
            SavedQuery::Mcp {
                comment,
                connection: text("mcp").unwrap_or_default(),
                tool: text("tool").unwrap_or_default(),
                arguments: entry.get("arguments"),
            }
        } else {
            SavedQuery::Sql {
                comment,
                sql: text("sql").unwrap_or_default(),
                datasource: text("datasource"),
            }
        }
    }
}

/// The JSON schema of one saved query for a tool that accepts them: `sql_item`
/// (the SQL form that tool already took) or an MCP call.
pub fn item_schema(sql_item: Value) -> Value {
    serde_json::json!({
        "anyOf": [
            sql_item,
            {
                "type": "object",
                "description": "An MCP tool call, made with call_mcp_tool",
                "properties": {
                    "comment": { "type": "string", "description": "Why this call matters for the watch" },
                    "mcp": { "type": "string", "description": "Slug of the workspace's MCP connection" },
                    "tool": { "type": "string", "description": "Name of the connection's tool" },
                    "arguments": { "type": "object", "description": "Arguments passed to the tool" }
                },
                "required": ["comment", "mcp", "tool"]
            }
        ]
    })
}

/// What is wrong with one MCP call entry. It names what it calls.
pub fn check_mcp_call(connection: &str, tool: &str) -> Result<(), &'static str> {
    if connection.trim().is_empty() || tool.trim().is_empty() {
        return Err("An MCP query needs a connection and a tool");
    }
    Ok(())
}

/// Refuse an entry that says it is both SQL and an MCP call, rather than
/// guess which was meant, and an MCP call with nothing to call.
pub fn check_queries(queries: &Value) -> Result<(), String> {
    for (index, entry) in queries.as_array().into_iter().flatten().enumerate() {
        let number = index + 1;
        if entry.get("sql").is_some() && entry.get("mcp").is_some() {
            return Err(format!(
                "Query {number} has both `sql` and `mcp`. A reference query is either SQL \
                 (comment, sql, datasource) or an MCP tool call (comment, mcp, tool, \
                 arguments): send only one of the two."
            ));
        }
        if let SavedQuery::Mcp { connection, tool, .. } = SavedQuery::read(entry) {
            check_mcp_call(connection, tool).map_err(|error| format!("Query {number}: {error}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_entry_with_mcp_is_a_call_and_any_other_is_sql() {
        let call = json!({"comment": "c", "mcp": "tracker", "tool": "list", "arguments": {"a": 1}});
        assert_eq!(
            SavedQuery::read(&call),
            SavedQuery::Mcp {
                comment: "c",
                connection: "tracker",
                tool: "list",
                arguments: Some(&json!({"a": 1})),
            }
        );
        let sql = json!({"sql": "SELECT 1"});
        assert_eq!(
            SavedQuery::read(&sql),
            SavedQuery::Sql {
                comment: "",
                sql: "SELECT 1",
                datasource: None,
            }
        );
    }

    #[test]
    fn only_an_entry_that_is_both_is_refused() {
        let one_of_each = json!([{"sql": "SELECT 1"}, {"mcp": "tracker", "tool": "list"}]);
        assert_eq!(check_queries(&one_of_each), Ok(()));
        let both = json!([{"sql": "SELECT 1"}, {"sql": "SELECT 1", "mcp": "tracker"}]);
        assert!(check_queries(&both).unwrap_err().starts_with("Query 2 has both"));
    }

    #[test]
    fn an_mcp_call_with_nothing_to_call_is_refused() {
        for entry in [
            json!({"mcp": "tracker"}),
            json!({"mcp": " ", "tool": "list"}),
            json!({"mcp": "tracker", "tool": 1}),
        ] {
            assert_eq!(
                check_queries(&json!([{"sql": "SELECT 1"}, entry])),
                Err("Query 2: An MCP query needs a connection and a tool".into())
            );
        }
    }
}
