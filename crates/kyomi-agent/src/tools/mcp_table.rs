// SPDX-License-Identifier: AGPL-3.0-or-later

//! The table behind an `mcp` chart source, for the browser route and the
//! server-rendered charts alike: one tool call, its payload, and the chart's
//! `result:` block read by ChartML.

use chartml_core::data::DataTable;
use chartml_core::{FetchError, ResultFormat, ResultSpec, decode_result};
use kyomi_auth::mcp_call::{McpActor, McpCallError, McpResultFormat, call_mcp, mcp_payload};
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use kyomi_core::DbPool;
use serde_json::{Map, Value};

/// Why there is no table.
#[derive(Debug, thiserror::Error)]
pub enum McpTableError {
    #[error(transparent)]
    Call(#[from] McpCallError),
    /// The payload does not match the chart's `result:` block: what was
    /// expected and found.
    #[error("{0}")]
    Decode(String),
}

/// What an `mcp` source asks for.
pub struct McpTableSource<'a> {
    pub connection: &'a str,
    pub tool: &'a str,
    pub arguments: Map<String, Value>,
    pub result: &'a ResultSpec,
}

/// Call the tool `source` names as `actor` and read what it answers as the
/// source's `result:` block says.
pub async fn mcp_table(
    mcp: &McpAuthorizer,
    db: &DbPool,
    encryption_key: &[u8; 32],
    actor: McpActor<'_>,
    source: McpTableSource<'_>,
) -> Result<DataTable, McpTableError> {
    let McpTableSource {
        connection,
        tool,
        arguments,
        result,
    } = source;
    let format = match result.format {
        ResultFormat::Csv => McpResultFormat::Csv,
        ResultFormat::Records | ResultFormat::ColumnsRows => McpResultFormat::Json,
    };
    let answer = call_mcp(mcp, db, encryption_key, actor, connection, tool, arguments).await?;
    let payload = mcp_payload(answer, format)?;
    decode_result(&payload, result).map_err(|error| match error {
        FetchError::DecodeFailed(message) => McpTableError::Decode(message),
        other => McpTableError::Decode(other.to_string()),
    })
}
