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
//! - Messages are forwarded concurrently, so a cancellation can overtake a long
//!   tool call. The bridge exits once stdin is closed and the in-flight requests
//!   have been answered.

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use kyomi_types::local_agent::CHAT_BINDING_HEADER;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// Environment variable naming the `/mcp` URL to forward to.
const URL_VARIABLE: &str = "KYOMI_MCP_URL";
/// Environment variable carrying the chat binding token.
const BINDING_VARIABLE: &str = "KYOMI_CHAT_BINDING";
const SESSION_HEADER: &str = "mcp-session-id";
/// JSON-RPC server-error code for a failure to reach or use the server.
const TRANSPORT_ERROR_CODE: i64 = -32000;

/// Where to forward and which chat the calls belong to.
#[derive(Clone)]
pub struct BridgeConfig {
    pub url: String,
    pub binding: String,
}

impl BridgeConfig {
    fn from_env() -> Result<Self, String> {
        let read = |name: &str| {
            std::env::var(name)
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
    match runtime.block_on(run(config, input, tokio::io::stdout())) {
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
    let client = reqwest::Client::new();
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

    let mut in_flight = JoinSet::new();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line).await? == 0 {
            break;
        }
        let message = line.trim();
        if message.is_empty() {
            continue;
        }
        let message = message.to_owned();
        let (client, config, session, lines) =
            (client.clone(), config.clone(), session.clone(), lines.clone());
        in_flight.spawn(async move {
            if let Some(answer) = forward(&client, &config, &session, &message).await {
                // The writer outlives every sender; a send fails only if it died on
                // a stdout error, which `run` reports below.
                let _ = lines.send(answer);
            }
        });
    }
    while in_flight.join_next().await.is_some() {}
    drop(lines);
    writer.await.map_err(std::io::Error::other)?
}

/// Forward one message. Returns the line to write to stdout, if any.
async fn forward(
    client: &reqwest::Client,
    config: &BridgeConfig,
    session: &Mutex<Option<String>>,
    message: &str,
) -> Option<String> {
    let parsed: Option<Value> = serde_json::from_str(message).ok();
    // A notification has no `id` and is never answered on stdout.
    let id = parsed.as_ref().and_then(|value| value.get("id")).cloned();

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
            id.map(|id| error_response(id, &reason))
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

fn error_response(id: Value, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": TRANSPORT_ERROR_CODE, "message": message },
    })
    .to_string()
}
