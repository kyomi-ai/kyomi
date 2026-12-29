// SPDX-License-Identifier: AGPL-3.0-or-later

//! The only code that calls a tool on a workspace's MCP connection.
//!
//! The acting user and workspace come from the server; the connection, tool and
//! arguments come from a chart or a model. The credential is the connection's
//! shared one, or the acting user's own in private mode, and never anyone
//! else's. Each call opens a client, lists the tools, calls one and closes.
//! Nothing is kept between calls, nothing is retried, and how many run at once
//! is not limited.

use kyomi_core::{DbPool, Error};
use kyomi_mcp_client::{DispatchCertainty, ErrorKind, Limits, McpClient, RpcOutcome, ToolCatalog};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Map, Value};

use crate::mcp_connection_oauth::{McpAuthorizationError, McpAuthorizer};
use crate::mcp_connection_service::{McpSecret, connection_by_slug};

/// Who a call runs as, as the server knows them.
#[derive(Clone, Copy, Debug)]
pub struct McpActor<'a> {
    pub workspace_id: &'a str,
    pub user_id: &'a str,
}

/// Why a call gave no result. No variant carries an address, a header or a
/// credential.
#[derive(Debug, thiserror::Error)]
pub enum McpCallError {
    #[error("No MCP connection named {0}")]
    ConnectionNotFound(String),
    #[error("{}", sign_in(.0, *.1))]
    NotSignedIn(String, McpCredentialMode),
    #[error("{} again", sign_in(.0, *.1))]
    NeedsSignInAgain(String, McpCredentialMode),
    #[error("The server has no tool named {0}")]
    ToolNotFound(String),
    /// The server lists the tool, but its definition cannot be used.
    #[error("The server's tool {0} was rejected: {1}")]
    ToolRejected(String, &'static str),
    /// The argument's name, from the server's schema. Nothing was sent for the
    /// tool call.
    #[error(
        "The argument {0} cannot be sent to this server: it must be text, true or false, or a whole number from -(2^53-1) to 2^53-1"
    )]
    InvalidArguments(String),
    /// The server's own text, with the credential sent to it hidden.
    #[error("The server answered with an error: {0}")]
    RemoteError(String),
    /// What was expected and found.
    #[error("The result is not tabular: {0}")]
    NotTabular(String),
    /// A chart's table is over the row cap of server-side rendering.
    #[error("The result has more than {0} rows")]
    TooLarge(u32),
    /// The certainty says whether the request that failed was sent.
    #[error("{}", .1.describe(.0))]
    Unavailable(String, UnavailableReason, DispatchCertainty),
    /// A database or decryption failure. The cause is logged, not shown.
    #[error("The MCP call failed inside Kyomi")]
    Internal(#[source] Error),
}

impl McpCallError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ConnectionNotFound(_) => "connection_not_found",
            Self::NotSignedIn(..) => "not_signed_in",
            Self::NeedsSignInAgain(..) => "needs_sign_in_again",
            Self::ToolNotFound(_) | Self::ToolRejected(..) => "tool_not_found",
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::RemoteError(_) => "remote_error",
            Self::NotTabular(_) => "not_tabular",
            Self::TooLarge(_) => "too_large",
            Self::Unavailable(..) => "unavailable",
            Self::Internal(_) => "internal",
        }
    }

    /// The connection's slug, where signing in to it would help.
    pub fn sign_in_to(&self) -> Option<&str> {
        match self {
            Self::NotSignedIn(connection, _) | Self::NeedsSignInAgain(connection, _) => {
                Some(connection)
            }
            _ => None,
        }
    }

    fn internal(error: Error) -> Self {
        tracing::error!(%error, "MCP call failed inside Kyomi");
        Self::Internal(error)
    }
}

/// Who can sign in to a connection.
fn sign_in(connection: &str, mode: McpCredentialMode) -> String {
    match mode {
        McpCredentialMode::Private => format!("Sign in to {connection}"),
        McpCredentialMode::Shared => format!("An admin must sign in to {connection}"),
    }
}

/// Why a connection could not be used. No text of it carries an address, a
/// header, a credential or anything a server said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnavailableReason {
    /// A timeout, or a DNS or transport failure.
    NoAnswer,
    /// 401 or 403 from a server of a connection that sends no credential.
    SignInRequired,
    /// Any other HTTP status.
    Status(u16),
    /// Anything else, including a request that was never sent.
    Unusable,
    /// The sign-in's provider did not renew it.
    RenewalFailed,
}

impl UnavailableReason {
    fn describe(self, connection: &str) -> String {
        match self {
            Self::NoAnswer => format!("{connection} did not answer"),
            Self::SignInRequired => format!(
                "{connection} asks for a sign-in, but this connection is set up without one"
            ),
            Self::Status(status) => format!("{connection} answered with HTTP {status}"),
            Self::Unusable => {
                format!("Kyomi could not use the server {connection} or its answer")
            }
            Self::RenewalFailed => format!(
                "The sign-in to {connection} could not be renewed because its provider did not answer or returned an error; try again"
            ),
        }
    }
}

/// Call `tool` on the connection `connection` names and return the server's raw
/// result.
pub async fn call_mcp(
    mcp: &McpAuthorizer,
    pool: &DbPool,
    key: &[u8; 32],
    actor: McpActor<'_>,
    connection: &str,
    tool: &str,
    arguments: Map<String, Value>,
) -> Result<Value, McpCallError> {
    let session = Session::open(mcp, pool, key, actor, connection).await?;
    let result = session.call(tool, arguments).await;
    session.close().await;
    result
}

/// The tools of the connection `connection` names, as the server lists them,
/// for the same user and credential as [`call_mcp`].
pub async fn list_mcp_tools(
    mcp: &McpAuthorizer,
    pool: &DbPool,
    key: &[u8; 32],
    actor: McpActor<'_>,
    connection: &str,
) -> Result<ToolCatalog, McpCallError> {
    let session = Session::open(mcp, pool, key, actor, connection).await?;
    let tools = session.tools().await;
    session.close().await;
    tools
}

/// One open client, for one call.
struct Session<'a> {
    client: McpClient,
    connection: &'a str,
    sent: Sent,
}

/// The credential sent to the server and the connection's mode, if a credential
/// was sent. A server can repeat it in its own words, which people read, so every
/// exact copy of it in them is hidden before they leave [`Session`].
struct Sent(Option<(McpSecret, McpCredentialMode)>);

impl Sent {
    fn from_header(header: Option<&str>, mode: McpCredentialMode) -> Self {
        Self(header.map(|header| {
            let credential = header.strip_prefix("Bearer ").unwrap_or(header);
            (McpSecret(credential.to_owned()), mode)
        }))
    }

    /// The mode if a credential was sent, so that a refusal means signing in
    /// again, by whoever that mode says.
    fn signed(&self) -> Option<McpCredentialMode> {
        self.0.as_ref().map(|(_, mode)| *mode)
    }

    fn hide(&self, text: String) -> String {
        match self.0.as_ref().map(|(secret, _)| secret.expose()) {
            Some(credential) if !credential.is_empty() => text.replace(credential, "[hidden]"),
            _ => text,
        }
    }

    /// [`Sent::hide`] on every string and object key of `value`.
    fn hide_in(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.hide(std::mem::take(text)),
            Value::Array(items) => items.iter_mut().for_each(|item| self.hide_in(item)),
            Value::Object(entries) => {
                *entries = std::mem::take(entries)
                    .into_iter()
                    .map(|(key, mut item)| {
                        self.hide_in(&mut item);
                        (self.hide(key), item)
                    })
                    .collect();
            }
            _ => {}
        }
    }
}

impl<'a> Session<'a> {
    async fn open(
        mcp: &McpAuthorizer,
        pool: &DbPool,
        key: &[u8; 32],
        actor: McpActor<'_>,
        connection: &'a str,
    ) -> Result<Self, McpCallError> {
        let not_found = || McpCallError::ConnectionNotFound(connection.to_owned());
        let (id, mode) = connection_by_slug(pool, actor.workspace_id, connection)
            .await
            .map_err(McpCallError::internal)?
            .ok_or_else(not_found)?;
        let authorization = mcp
            .authorization(pool, actor.workspace_id, actor.user_id, &id, key)
            .await
            .map_err(|error| match error {
                McpAuthorizationError::ConnectionNotFound => not_found(),
                McpAuthorizationError::NotSignedIn => {
                    McpCallError::NotSignedIn(connection.to_owned(), mode)
                }
                McpAuthorizationError::SignInRejected | McpAuthorizationError::RenewalRefused => {
                    McpCallError::NeedsSignInAgain(connection.to_owned(), mode)
                }
                McpAuthorizationError::RenewalUnreachable => {
                    McpCallError::Unavailable(
                        connection.to_owned(),
                        UnavailableReason::RenewalFailed,
                        // The call is made only after the renewal.
                        DispatchCertainty::NotSent,
                    )
                }
                McpAuthorizationError::Internal(error) => McpCallError::internal(error),
            })?;
        let sent = Sent::from_header(authorization.header.as_deref(), mode);
        let client = McpClient::connect(
            mcp.transport(),
            authorization.endpoint,
            authorization.header,
            Limits::default(),
        )
        .await
        .map_err(|error| failure(connection, sent.signed(), &error))?
        .map_err(|words| McpCallError::RemoteError(sent.hide(words)))?;
        Ok(Self {
            client,
            connection,
            sent,
        })
    }

    async fn tools(&self) -> Result<ToolCatalog, McpCallError> {
        self.client
            .list_tools_answer()
            .await
            .map_err(|error| failure(self.connection, self.sent.signed(), &error))?
            .map_err(|words| McpCallError::RemoteError(self.sent.hide(words)))
    }

    async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<Value, McpCallError> {
        // The listing also gives the client the input schema, which decides
        // which headers a 2026-07-28 call carries.
        let catalog = self.tools().await?;
        if !catalog
            .tools
            .iter()
            .any(|listed| listed.get("name").and_then(Value::as_str) == Some(tool))
        {
            return Err(
                match catalog.rejected.iter().find(|rejected| rejected.name == tool) {
                    Some(rejected) => McpCallError::ToolRejected(
                        tool.to_owned(),
                        rejected.reason.as_str(),
                    ),
                    None => McpCallError::ToolNotFound(tool.to_owned()),
                },
            );
        }
        match self
            .client
            .call_tool(tool, Value::Object(arguments))
            .await
            .map_err(|error| match &error.argument {
                Some(argument) => McpCallError::InvalidArguments(argument.clone()),
                None => failure(self.connection, self.sent.signed(), &error),
            })?
        {
            RpcOutcome::Result(mut result) => {
                if result.get("isError").and_then(Value::as_bool) == Some(true) {
                    self.sent.hide_in(&mut result);
                    // A credential that is part of this key must not turn an
                    // error into a success.
                    result["isError"] = Value::Bool(true);
                }
                Ok(result)
            }
            RpcOutcome::RemoteError { message, .. } => {
                Err(McpCallError::RemoteError(self.sent.hide(message)))
            }
        }
    }

    /// A close that fails leaves the call's answer as it was.
    async fn close(&self) {
        if let Err(error) = self.client.close().await {
            tracing::warn!(connection = %self.connection, %error, "MCP session could not be closed");
        }
    }
}

fn failure(
    connection: &str,
    signed: Option<McpCredentialMode>,
    error: &kyomi_mcp_client::Error,
) -> McpCallError {
    let reason = match error.kind {
        ErrorKind::Http(401 | 403) => match signed {
            Some(mode) => return McpCallError::NeedsSignInAgain(connection.to_owned(), mode),
            None => UnavailableReason::SignInRequired,
        },
        ErrorKind::Http(status) => UnavailableReason::Status(status),
        ErrorKind::Deadline | ErrorKind::Dns | ErrorKind::Transport => UnavailableReason::NoAnswer,
        _ => UnavailableReason::Unusable,
    };
    tracing::warn!(%connection, %error, "MCP server could not be used");
    McpCallError::Unavailable(connection.to_owned(), reason, error.dispatch)
}

/// How a chart reads a result's text block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpResultFormat {
    Json,
    Csv,
}

/// What a tool result marked `isError` says: its text blocks.
pub fn mcp_error_text(result: &Value) -> String {
    let text: Vec<&str> = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    text.join("\n")
}

/// Whether `structuredContent` only repeats the result's text. Servers whose
/// tools return a string send it twice: as the only text block, and again as
/// `{"result": <that string>}`.
fn repeats_the_text(structured: &Value, result: &Value) -> bool {
    let Some(wrapped) = structured
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("result"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    matches!(
        result.get("content").and_then(Value::as_array).map(Vec::as_slice),
        Some([block]) if block.get("type").and_then(Value::as_str) == Some("text")
            && block.get("text").and_then(Value::as_str) == Some(wrapped)
    )
}

/// A result's `structuredContent`, unless it only repeats the result's text.
/// What a chart reads and what an agent is shown both go by this.
pub fn structured_content(result: &Value) -> Option<&Value> {
    let structured = result.get("structuredContent")?;
    (!repeats_the_text(structured, result)).then_some(structured)
}

/// The payload of a tool result, for charts (design §6 step 1):
/// [`structured_content`] if there is any, otherwise the text of the only
/// content block, parsed as JSON unless `format` is CSV.
pub fn mcp_payload(mut result: Value, format: McpResultFormat) -> Result<Value, McpCallError> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(McpCallError::RemoteError(mcp_error_text(&result)));
    }
    if structured_content(&result).is_some() {
        return Ok(result["structuredContent"].take());
    }
    let not_tabular = |found: String| {
        McpCallError::NotTabular(format!(
            "expected structured content or exactly one text block, found {found}"
        ))
    };
    let blocks = result
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| not_tabular("no content".into()))?;
    let [block] = blocks.as_slice() else {
        return Err(not_tabular(format!("{} content blocks", blocks.len())));
    };
    let text = (block.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| block.get("text").and_then(Value::as_str))
        .flatten()
        .ok_or_else(|| not_tabular("one block that is not text".into()))?;
    match format {
        McpResultFormat::Csv => Ok(Value::String(text.to_owned())),
        McpResultFormat::Json => serde_json::from_str(text)
            .map_err(|_| McpCallError::NotTabular("the text block is not JSON".into())),
    }
}

#[cfg(test)]
mod tests;
