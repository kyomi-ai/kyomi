// SPDX-License-Identifier: AGPL-3.0-or-later

//! The watch form's state for one saved query. It holds the entry as stored
//! and changes only the fields a person edits, so saving an untouched watch
//! writes back exactly what was there.

use kyomi_types::watch_query::SavedQuery;
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct WatchQueryForm {
    entry: Value,
    /// What the person typed in an MCP call's arguments field, once they have.
    arguments_text: Option<String>,
}

impl WatchQueryForm {
    pub(super) fn from_entries(queries: Option<&Value>) -> Vec<Self> {
        queries
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|entry| Self {
                entry: entry.clone(),
                arguments_text: None,
            })
            .collect()
    }

    /// The blank entry "Add Query" makes: a SQL query.
    pub(super) fn new_sql() -> Self {
        Self {
            entry: serde_json::json!({"comment": "", "sql": ""}),
            arguments_text: None,
        }
    }

    pub(super) fn read(&self) -> SavedQuery<'_> {
        SavedQuery::read(&self.entry)
    }

    pub(super) fn set_text(&mut self, key: &str, value: String) {
        if let Some(entry) = self.entry.as_object_mut() {
            entry.insert(key.into(), Value::String(value));
        }
    }

    pub(super) fn set_datasource(&mut self, datasource: Option<String>) {
        if let Some(datasource) = datasource {
            self.set_text("datasource", datasource);
        } else if let Some(entry) = self.entry.as_object_mut() {
            entry.remove("datasource");
        }
    }

    /// What the arguments field shows.
    pub(super) fn arguments_text(&self) -> String {
        match &self.arguments_text {
            Some(text) => text.clone(),
            None => self
                .entry
                .get("arguments")
                .map(|arguments| format!("{arguments:#}"))
                .unwrap_or_default(),
        }
    }

    pub(super) fn set_arguments_text(&mut self, text: String) {
        self.arguments_text = Some(text);
    }

    /// Why the typed arguments cannot be saved, if they cannot.
    pub(super) fn arguments_error(&self) -> Option<&'static str> {
        self.parsed_arguments().err()
    }

    /// `Ok(None)`: the field was not touched.
    fn parsed_arguments(&self) -> Result<Option<Option<Value>>, &'static str> {
        let Some(text) = &self.arguments_text else {
            return Ok(None);
        };
        if text.trim().is_empty() {
            return Ok(Some(None));
        }
        serde_json::from_str::<Map<String, Value>>(text)
            .map(|arguments| Some(Some(Value::Object(arguments))))
            .map_err(|_| "Arguments must be a JSON object")
    }

    /// The entry with the typed arguments, or why it cannot be saved.
    fn value(&self) -> Result<Value, &'static str> {
        let mut value = self.entry.clone();
        let arguments = self.parsed_arguments()?;
        if let (Some(arguments), Some(entry)) = (arguments, value.as_object_mut()) {
            match arguments {
                Some(arguments) => entry.insert("arguments".into(), arguments),
                None => entry.remove("arguments"),
            };
        }
        Ok(value)
    }

    /// The entry to save. An MCP call names what it calls.
    fn checked_value(&self) -> Result<Value, &'static str> {
        if let SavedQuery::Mcp { connection, tool, .. } = self.read()
            && (connection.trim().is_empty() || tool.trim().is_empty())
        {
            return Err("An MCP query needs a connection and a tool");
        }
        self.value()
    }

    /// A SQL entry with no SQL is an unfilled row, and is left out.
    fn is_filled(&self) -> bool {
        !matches!(self.read(), SavedQuery::Sql { sql, .. } if sql.trim().is_empty())
    }
}

/// The entries to save, or what stops them being saved.
pub(super) fn entries_to_save(queries: &[WatchQueryForm]) -> Result<Vec<Value>, String> {
    queries
        .iter()
        .enumerate()
        .filter(|(_, query)| query.is_filled())
        .map(|(index, query)| {
            query
                .checked_value()
                .map_err(|error| format!("Query {}: {error}", index + 1))
        })
        .collect()
}

/// The entries as the watch copilot is told about them: arguments that do not
/// parse yet show as last stored.
pub(super) fn current_entries(queries: &[WatchQueryForm]) -> Vec<Value> {
    queries
        .iter()
        .filter(|query| query.is_filled())
        .map(|query| query.value().unwrap_or_else(|_| query.entry.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stored() -> Value {
        json!([
            {"comment": "Revenue", "sql": "SELECT 1"},
            {"comment": "Orders", "sql": "SELECT 2", "datasource": null},
            {"comment": "Blocked", "mcp": "tracker", "tool": "list_issues",
             "arguments": {"state": "blocked"}},
            {"comment": "All", "mcp": "tracker", "tool": "list_issues"},
        ])
    }

    #[test]
    fn saving_without_changes_leaves_every_entry_as_stored() {
        let queries = WatchQueryForm::from_entries(Some(&stored()));
        assert_eq!(Value::Array(entries_to_save(&queries).unwrap()), stored());
        assert_eq!(Value::Array(current_entries(&queries)), stored());
    }

    #[test]
    fn an_edit_changes_only_its_field() {
        let mut queries = WatchQueryForm::from_entries(Some(&stored()));
        queries[2].set_text("comment", "Stuck".into());
        queries[2].set_arguments_text(r#"{"state": "stuck"}"#.into());
        queries[3].set_arguments_text("  ".into());
        let saved = entries_to_save(&queries).unwrap();
        assert_eq!(
            saved[2],
            json!({"comment": "Stuck", "mcp": "tracker", "tool": "list_issues",
                   "arguments": {"state": "stuck"}})
        );
        assert_eq!(saved[3], stored()[3]);
    }

    #[test]
    fn arguments_that_are_not_an_object_block_saving() {
        let mut queries = WatchQueryForm::from_entries(Some(&stored()));
        for text in ["{", "[1]", "1"] {
            queries[2].set_arguments_text(text.into());
            assert!(queries[2].arguments_error().is_some(), "{text}");
            assert_eq!(
                entries_to_save(&queries),
                Err("Query 3: Arguments must be a JSON object".into())
            );
            // The copilot still sees the entry, as stored.
            assert_eq!(current_entries(&queries)[2], stored()[2]);
            assert_eq!(queries[2].arguments_text(), text);
        }
    }

    #[test]
    fn an_mcp_entry_without_a_connection_or_tool_blocks_saving() {
        for field in ["mcp", "tool"] {
            let mut queries = WatchQueryForm::from_entries(Some(&stored()));
            queries[2].set_text(field, " ".into());
            assert_eq!(
                entries_to_save(&queries),
                Err("Query 3: An MCP query needs a connection and a tool".into())
            );
        }
    }

    #[test]
    fn an_unfilled_sql_row_is_left_out_and_an_mcp_entry_is_not() {
        let mut queries = vec![WatchQueryForm::new_sql()];
        assert_eq!(entries_to_save(&queries), Ok(vec![]));
        queries.extend(WatchQueryForm::from_entries(Some(&json!([
            {"mcp": "tracker", "tool": "list_issues"}
        ]))));
        assert_eq!(entries_to_save(&queries).unwrap().len(), 1);
    }
}
