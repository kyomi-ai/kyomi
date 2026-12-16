// SPDX-License-Identifier: AGPL-3.0-or-later

//! `kyomi-desktop --mcp-stdio-bridge` (the desktop calls [`run_from_process`]): a stdio MCP server that forwards to Kyomi's
//! own `/mcp` endpoint (KYO-1005 design §5.2).
//!
//! Every ACP agent can run a stdio MCP server, so Kyomi hands each agent this
//! bridge. It reads newline-delimited JSON-RPC from stdin, `POST`s each message to
//! `KYOMI_MCP_URL` with the chat binding in `X-Kyomi-Chat-Binding` and the
//! `Mcp-Session-Id` the server gave it, and writes each JSON response body as one
//! line to stdout.
//!
//! - Stdout carries protocol lines only; all logging goes to stderr.
//! - A `202 Accepted` produces no output. A JSON-RPC notification (a message with
//!   no `id`) never produces output, whatever the server answered.
//! - A failed request (HTTP error, unreachable server, unreadable body) becomes a
//!   JSON-RPC error response for that request's id.
//! - `Mcp-Session-Id` is adopted from any response that carries one, which covers
//!   both `initialize` and the server's session auto-heal.
//! - A line that is not a JSON object is answered with a JSON-RPC error (null id)
//!   and not forwarded.
//! - Messages are forwarded concurrently, so a cancellation can overtake a long
//!   tool call. The bridge exits as soon as stdin is closed (the agent has
//!   finished with it, so any unanswered request is abandoned) or stdout can no
//!   longer be written (nobody can read the answers, so no further call is made).

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use kyomi_types::local_agent::CHAT_BINDING_HEADER;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// Environment variable naming the `/mcp` URL to forward to.
const URL_VARIABLE: kyomi_core::env_vars::EnvName = kyomi_core::env_name!("KYOMI_MCP_URL");
/// Environment variable carrying the chat binding token.
const BINDING_VARIABLE: kyomi_core::env_vars::EnvName =
    kyomi_core::env_name!("KYOMI_CHAT_BINDING");
const SESSION_HEADER: &str = "mcp-session-id";
/// JSON-RPC server-error code for a failure to reach or use the server.
const TRANSPORT_ERROR_CODE: i64 = -32000;
const PARSE_ERROR_CODE: i64 = -32700;
const INVALID_REQUEST_CODE: i64 = -32600;

/// Where to forward and which chat the calls belong to.
#[derive(Clone)]
pub struct BridgeConfig {
    pub url: String,
    pub binding: String,
}

impl BridgeConfig {
    fn from_env() -> Result<Self, String> {
        let read = |name: kyomi_core::env_vars::EnvName| {
            kyomi_core::env_vars::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} is not set"))
        };
        Ok(Self {
            url: read(URL_VARIABLE)?,
            binding: read(BINDING_VARIABLE)?,
        })
    }
}

/// Entry point for `--mcp-stdio-bridge`. Runs before any Tauri, mode or tracing
/// setup, and never writes anything but protocol lines to stdout.
pub fn run_from_process() -> ExitCode {
    let config = match BridgeConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("kyomi mcp bridge: {error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("kyomi mcp bridge: cannot start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let input = tokio::io::BufReader::new(tokio::io::stdin());
    let outcome = runtime.block_on(run(config, input, tokio::io::stdout()));
    // A thread may still be blocked reading stdin (when stdout failed first);
    // dropping the runtime would wait for it forever.
    runtime.shutdown_background();
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kyomi mcp bridge: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Forward every line of `input` and write the answers to `output` until `input`
/// ends and every request has been answered.
pub async fn run<R, W>(config: BridgeConfig, mut input: R, mut output: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    // Kyomi's own server on this machine: never through the user's proxy (the
    // environment an agent inherits may set one), and never follow a redirect.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(std::io::Error::other)?;
    let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (lines, mut queue) = mpsc::unbounded_channel::<String>();
    // One writer, so concurrent answers never interleave within a line.
    let writer = tokio::spawn(async move {
        while let Some(line) = queue.recv().await {
            output.write_all(line.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let mut writer = writer;
    let mut in_flight = JoinSet::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = tokio::select! {
            read = input.read_until(b'\n', &mut line) => read?,
            // The writer only ends early when stdout failed.
            ended = &mut writer => {
                in_flight.abort_all();
                return match ended.map_err(std::io::Error::other)? {
                    Ok(()) => Err(std::io::Error::other("stdout closed")),
                    Err(error) => Err(error),
                };
            }
        };
        if read == 0 {
            break;
        }
        let message = match parse_line(&line) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            // Answered here, not in a task, so that EOF cannot abandon it.
            Err(answer) => {
                let _ = lines.send(answer);
                continue;
            }
        };
        let (client, config, session, lines) =
            (client.clone(), config.clone(), session.clone(), lines.clone());
        in_flight.spawn(async move {
            let (message, id) = message;
            if let Some(answer) = forward(&client, &config, &session, &message, id).await {
                // The writer outlives every sender unless stdout failed, which the
                // loop above notices and reports.
                let _ = lines.send(answer);
            }
        });
    }
    // Stdin closed: abandon whatever is still in flight.
    in_flight.abort_all();
    drop(lines);
    writer.await.map_err(std::io::Error::other)?
}

/// Check one input line. `Ok(None)` for a blank line, `Ok(Some(text))` for a JSON
/// object to forward (with its `id`, absent for a notification), and `Err(answer)`
/// for a line that gets a local JSON-RPC error.
fn parse_line(line: &[u8]) -> Result<Option<(String, Option<Value>)>, String> {
    let text = std::str::from_utf8(line).map_err(|error| {
        error_response(
            Value::Null,
            PARSE_ERROR_CODE,
            &format!("Parse error: {error}"),
        )
    })?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) if value.is_object() => Ok(Some((text.to_owned(), value.get("id").cloned()))),
        Ok(_) => Err(error_response(
            Value::Null,
            INVALID_REQUEST_CODE,
            "Invalid Request: expected a JSON-RPC object",
        )),
        Err(error) => Err(error_response(
            Value::Null,
            PARSE_ERROR_CODE,
            &format!("Parse error: {error}"),
        )),
    }
}

/// Forward one message (a JSON object, see [`parse_line`]) whose `id` is `id`.
/// Returns the line to write to stdout, if any.
async fn forward(
    client: &reqwest::Client,
    config: &BridgeConfig,
    session: &Mutex<Option<String>>,
    message: &str,
    id: Option<Value>,
) -> Option<String> {
    let mut request = client
        .post(&config.url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header(CHAT_BINDING_HEADER, &config.binding)
        .body(message.to_owned());
    let known_session = session.lock().ok().and_then(|guard| guard.clone());
    if let Some(known_session) = known_session {
        request = request.header(SESSION_HEADER, known_session);
    }

    let outcome = match request.send().await {
        Ok(response) => read_response(response, session).await,
        Err(error) => Err(format!("cannot reach Kyomi: {error}")),
    };
    // A notification (no `id`) is never answered on stdout.
    match outcome {
        Ok(None) => None,
        Ok(Some(body)) => match id {
            Some(_) => Some(body),
            None => {
                eprintln!("kyomi mcp bridge: dropped the answer to a notification");
                None
            }
        },
        Err(reason) => {
            eprintln!("kyomi mcp bridge: {reason}");
            id.map(|id| error_response(id, TRANSPORT_ERROR_CODE, &reason))
        }
    }
}

/// `Ok(None)` for `202 Accepted`, `Ok(Some(line))` for a JSON body, `Err` otherwise.
async fn read_response(
    response: reqwest::Response,
    session: &Mutex<Option<String>>,
) -> Result<Option<String>, String> {
    if let Some(new_session) = response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        && let Ok(mut guard) = session.lock()
    {
        *guard = Some(new_session.to_owned());
    }
    let status = response.status();
    if status == reqwest::StatusCode::ACCEPTED {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("Kyomi answered HTTP {status}"));
    }
    let body = response
        .text()
        .await
        .map_err(|error| format!("cannot read Kyomi's answer: {error}"))?;
    // Re-serialising guarantees exactly one line.
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("Kyomi's answer is not JSON: {error}"))?;
    Ok(Some(value.to_string()))
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
    .to_string()
}
