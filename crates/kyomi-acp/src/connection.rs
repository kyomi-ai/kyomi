// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi's end of an Agent Client Protocol connection to one local agent process
//! (design §3.5, §6.4, §6.6).
//!
//! [`AcpConnection::start`] speaks ACP v1 over the stdio of an [`AgentProcess`]:
//! it runs `initialize`, then offers `session/new`, `authenticate`, `session/prompt`
//! and `session/cancel`, and hands the agent's traffic to the caller as two streams: the
//! typed `session/update` notifications, and the permission requests, each with the
//! responder that answers it.
//!
//! - Kyomi advertises **no** client capabilities, so a conforming agent never asks it to
//!   read a file or run a terminal. A client method that arrives anyway (`fs/*`,
//!   `terminal/*`, `elicitation/create`, anything else) is answered with JSON-RPC
//!   `-32601` and logged at `warn` with the method name only.
//! - **Logging rule:** this module logs method names and request ids only. It never
//!   logs `session/new` parameters, the MCP server entries (the chat binding token
//!   travels in their `env`), the agent's environment or prompt content, and no type
//!   here derives or implements `Debug` over them.
//! - The connection does not own the process: whoever spawned the [`AgentProcess`]
//!   stops it. A connection that ends because the process died reports
//!   [`ConnectionError::TransportEnded`] with the process's last stderr output.

use std::path::Path;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AuthenticateRequest, CancelNotification, ClientCapabilities, InitializeRequest,
    InitializeResponse, Implementation, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification,
};
use agent_client_protocol::{
    Agent, Builder, ByteStreams, Client, ConnectionTo, Dispatch, Error as SdkError, ErrorCode, HandleDispatchFrom,
    Handled, Responder, is_connection_terminated, is_incoming_transport_closed,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::instrument::WithSubscriber;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::process::{AgentProcess, ExitInfo, ProcessWatch};

/// The ACP message types, for the callers that build and read them.
pub use agent_client_protocol::v1::schema;
use schema::{AuthMethod, ContentBlock, McpServer, SessionId, StopReason};

/// The one ACP version Kyomi speaks.
const SUPPORTED_VERSION: ProtocolVersion = ProtocolVersion::V1;

/// How long, once the transport has ended, to wait for the process to report its exit so
/// that the error carries the last words it wrote to stderr.
const EXIT_REPORT_WAIT: Duration = Duration::from_secs(2);

/// The app version sent as `clientInfo.version`: the release tag CI injects into the
/// build, as `kyomi-core`'s shared constants do, or this crate's own version in a local
/// build.
const CLIENT_VERSION: &str = match option_env!("KYOMI_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// What went wrong talking to an agent.
#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    /// The process's stdin and stdout were already taken by someone else.
    #[error("the agent's standard streams are already in use")]
    StdioTaken,
    /// The agent answered `initialize` with another protocol version.
    #[error("the agent speaks ACP version {agent}; Kyomi supports version {supported}", supported = SUPPORTED_VERSION.as_u16())]
    ProtocolMismatch { agent: u16 },
    /// `session/new` failed with `auth_required` (-32000). Offer the user one of the
    /// agent's own sign-in methods and then call [`AcpConnection::authenticate`].
    #[error("the agent needs you to sign in")]
    AuthRequired { auth_methods: Vec<AuthMethod> },
    /// The agent's output ended: it exited or closed its stdout. `stderr_tail` is the
    /// last thing it wrote to stderr; `exit` is how it ended, if it had when this was
    /// reported.
    #[error("the agent's connection ended{}", exit_suffix(.exit))]
    TransportEnded {
        exit: Option<ExitInfo>,
        stderr_tail: String,
    },
    /// The agent answered a request with a JSON-RPC error.
    #[error("the agent returned an error ({code}): {message}")]
    Agent { code: i32, message: String },
}

fn exit_suffix(exit: &Option<ExitInfo>) -> String {
    exit.map(|info| format!(" ({info})")).unwrap_or_default()
}

/// A `session/request_permission` request waiting for an answer. Answering is the
/// caller's job; nothing here decides, defaults or times out (design §6.4).
pub struct PermissionRequest {
    request: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    watch: ProcessWatch,
}

impl PermissionRequest {
    /// The agent's request: the session, the tool call and the options on offer.
    pub fn request(&self) -> &RequestPermissionRequest {
        &self.request
    }

    /// Answers with one of the offered options.
    pub fn select(self, option_id: impl Into<schema::PermissionOptionId>) -> Result<(), ConnectionError> {
        self.answer(RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
            option_id,
        )))
    }

    /// Answers that the request was cancelled (the turn was cancelled, or the process
    /// is being stopped).
    pub fn cancel(self) -> Result<(), ConnectionError> {
        self.answer(RequestPermissionOutcome::Cancelled)
    }

    /// Fails with [`ConnectionError::TransportEnded`] once the connection has noticed
    /// that it is over (closed, or the agent is gone): the answer has nowhere to go.
    /// Before that, the answer is queued and lost with the agent.
    fn answer(self, outcome: RequestPermissionOutcome) -> Result<(), ConnectionError> {
        let Self { responder, watch, .. } = self;
        // Sending a response fails only when the connection's outgoing queue is closed.
        responder
            .respond(RequestPermissionResponse::new(outcome))
            .map_err(|_| ended_now(&watch))
    }
}

/// The agent's `session/update` notifications, in the order it sent them.
pub type UpdateStream = mpsc::UnboundedReceiver<SessionNotification>;

/// The agent's permission requests, in the order it sent them.
pub type PermissionStream = mpsc::UnboundedReceiver<PermissionRequest>;

/// A live ACP connection to one agent process.
pub struct AcpConnection {
    connection: ConnectionTo<Agent>,
    watch: ProcessWatch,
    init: InitializeResponse,
    updates: Option<UpdateStream>,
    permissions: Option<PermissionStream>,
    stop: Option<oneshot::Sender<()>>,
    driver: Option<JoinHandle<()>>,
}

/// What the driver task reports once `initialize` is done.
type Ready = Result<(ConnectionTo<Agent>, InitializeResponse), ConnectionError>;

impl AcpConnection {
    /// Takes over the process's stdio, sends `initialize` and waits for the answer.
    /// Any failure leaves the process running; stopping it is the caller's job.
    pub async fn start(process: &mut AgentProcess) -> Result<Self, ConnectionError> {
        let (stdin, stdout) = process.take_stdio().ok_or(ConnectionError::StdioTaken)?;
        let watch = process.watch();
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (permissions_tx, permissions) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<Ready>();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let driver_watch = watch.clone();
        let permission_watch = watch.clone();
        let driver = tokio::spawn(
            async move {
            let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
            let mut ready_tx = Some(ready_tx);
            // The raw builder applies no protocol-version guard, so the agent's
            // `initialize` answer reaches `initialize` below, which reports a version
            // other than 1 as `ProtocolMismatch` instead of the SDK's generic error.
            let result = Builder::new(Client)
                .name("kyomi")
                .on_receive_notification(
                    async move |notification: SessionNotification, _connection| {
                        // A receiver that is gone means the caller no longer wants updates.
                        let _ = updates_tx.send(notification);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, _connection| {
                        tracing::debug!(
                            method = "session/request_permission",
                            id = ?responder.id(),
                            "agent request"
                        );
                        if let Err(unanswered) =
                            permissions_tx.send(PermissionRequest {
                                request,
                                responder,
                                watch: permission_watch.clone(),
                            })
                        {
                            // Nobody is listening: the only honest answer is "cancelled".
                            unanswered.0.cancel().ok();
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .with_handler(RejectUnsupported)
                .connect_with(transport, async |connection| {
                    // A dropped `start` (its `stop_tx` goes with it) ends the handshake
                    // too, so the driver never holds the pipes for a caller that left.
                    let outcome = tokio::select! {
                        outcome = initialize(&connection, &driver_watch) => outcome,
                        _ = &mut stop_rx => return Ok(()),
                    };
                    let init = match outcome {
                        Ok(init) => init,
                        Err(error) => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(error));
                            }
                            return Ok(());
                        }
                    };
                    if let Some(tx) = ready_tx.take()
                        && tx.send(Ok((connection.clone(), init))).is_err()
                    {
                        // `start` was dropped while waiting: nobody will use this.
                        return Ok(());
                    }
                    tokio::select! {
                        _ = &mut stop_rx => {}
                        () = connection.incoming_closed() => {}
                    }
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                tracing::debug!(code = i32::from(error.code), "ACP connection ended with an error");
            }
            }
            .with_subscriber(quiet_sdk_dispatch()),
        );

        let (connection, init) = match ready_rx.await {
            Ok(Ok(ready)) => ready,
            Ok(Err(error)) => {
                let _ = driver.await;
                return Err(error);
            }
            Err(_) => {
                // The driver ended without reporting: the transport failed before the
                // handshake could start.
                let _ = driver.await;
                return Err(transport_ended(&watch).await);
            }
        };

        Ok(Self {
            connection,
            watch,
            init,
            updates: Some(updates),
            permissions: Some(permissions),
            stop: Some(stop_tx),
            driver: Some(driver),
        })
    }

    /// What the agent said about itself in its `initialize` response: its name,
    /// capabilities and sign-in methods.
    pub fn agent(&self) -> &InitializeResponse {
        &self.init
    }

    /// The `session/update` stream. Returns it once; later calls return `None`.
    pub fn take_updates(&mut self) -> Option<UpdateStream> {
        self.updates.take()
    }

    /// The permission-request stream. Returns it once; later calls return `None`.
    pub fn take_permissions(&mut self) -> Option<PermissionStream> {
        self.permissions.take()
    }

    /// `session/new`. An `auth_required` answer becomes [`ConnectionError::AuthRequired`]
    /// carrying the agent's sign-in methods.
    pub async fn new_session(
        &self,
        cwd: &Path,
        mcp_servers: Vec<McpServer>,
    ) -> Result<NewSessionResponse, ConnectionError> {
        tracing::debug!(method = "session/new", "sending request");
        let request = NewSessionRequest::new(cwd).mcp_servers(mcp_servers);
        match self.connection.send_request(request).block_task().await {
            Ok(response) => Ok(response),
            Err(error) if error.code == ErrorCode::AUTH_REQUIRED => {
                Err(ConnectionError::AuthRequired {
                    auth_methods: self.init.auth_methods.clone(),
                })
            }
            Err(error) => Err(self.map_error(&error).await),
        }
    }

    /// `authenticate` with one of the methods the agent listed.
    pub async fn authenticate(&self, method_id: &str) -> Result<(), ConnectionError> {
        tracing::debug!(method = "authenticate", "sending request");
        let request = AuthenticateRequest::new(schema::AuthMethodId::new(method_id));
        match self.connection.send_request(request).block_task().await {
            Ok(_) => Ok(()),
            Err(error) => Err(self.map_error(&error).await),
        }
    }

    /// `session/prompt`: sends the user's content and waits for the turn to end. The
    /// agent's updates for the turn arrive on the update stream before this returns.
    pub async fn prompt(
        &self,
        session_id: &SessionId,
        blocks: Vec<ContentBlock>,
    ) -> Result<StopReason, ConnectionError> {
        tracing::debug!(method = "session/prompt", "sending request");
        let request = PromptRequest::new(session_id.clone(), blocks);
        match self.connection.send_request(request).block_task().await {
            Ok(PromptResponse { stop_reason, .. }) => Ok(stop_reason),
            Err(error) => Err(self.map_error(&error).await),
        }
    }

    /// The `session/cancel` notification for a running turn.
    pub fn cancel(&self, session_id: &SessionId) -> Result<(), ConnectionError> {
        tracing::debug!(method = "session/cancel", "sending notification");
        self.connection
            .send_notification(CancelNotification::new(session_id.clone()))
            .map_err(|error| self.map_error_blocking(&error))
    }

    /// Ends the connection and releases the agent's stdio. The process keeps running
    /// until its owner stops it.
    pub async fn close(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(driver) = self.driver.take() {
            let _ = driver.await;
        }
    }

    /// Whether `error` is the SDK reporting a connection that is over: a request cut off
    /// by the end of the transport, or a send on a connection that has already ended.
    fn has_ended(&self, error: &SdkError) -> bool {
        is_incoming_transport_closed(error)
            || is_connection_terminated(error)
            || self.connection.termination().is_some()
            || self.connection.is_incoming_closed()
    }

    async fn map_error(&self, error: &SdkError) -> ConnectionError {
        if self.has_ended(error) {
            return transport_ended(&self.watch).await;
        }
        agent_error(error)
    }

    /// For the methods that cannot wait for the process to report: the exit status and
    /// stderr are whatever is known now.
    fn map_error_blocking(&self, error: &SdkError) -> ConnectionError {
        if self.has_ended(error) {
            return ended_now(&self.watch);
        }
        agent_error(error)
    }
}

/// The SDK traces every JSON-RPC line it sends and receives at `TRACE` and redacts only
/// some of the secrets in them: `session/new` goes out with its working directory and the
/// MCP entry's name, command and arguments, and the agent's answers carry the text of
/// the conversation. The logging rule forbids that whatever filter the application
/// installs, so the connection's tasks run under a dispatcher that drops the SDK's
/// `TRACE` events and passes everything else, ours included, to the application's own
/// subscriber.
fn quiet_sdk_dispatch() -> tracing::Dispatch {
    let application = tracing::dispatcher::get_default(|current| current.clone());
    tracing::Dispatch::new(QuietSdk { application })
}

/// A subscriber that hands everything to the application's dispatcher except the SDK's
/// `TRACE` events.
struct QuietSdk {
    application: tracing::Dispatch,
}

impl QuietSdk {
    fn is_sdk_trace(metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::TRACE
            && metadata.target().starts_with("agent_client_protocol")
    }
}

impl tracing::Subscriber for QuietSdk {
    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        // Decided per event in `enabled`: the application's own filter may change.
        tracing::subscriber::Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        // The application's own hint is not readable from its dispatcher. Without a
        // hint tracing assumes `TRACE` for the whole process once this dispatcher is
        // registered. The tasks it wraps run only the SDK and this module: the SDK's
        // `TRACE` is dropped and nothing else logs below `DEBUG`.
        Some(tracing::metadata::LevelFilter::DEBUG)
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        !Self::is_sdk_trace(metadata) && self.application.enabled(metadata)
    }

    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        self.application.new_span(attributes)
    }

    fn record(&self, span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        self.application.record(span, values);
    }

    fn record_follows_from(&self, span: &tracing::span::Id, follows: &tracing::span::Id) {
        self.application.record_follows_from(span, follows);
    }

    fn event(&self, event: &tracing::Event<'_>) {
        self.application.event(event);
    }

    fn enter(&self, span: &tracing::span::Id) {
        self.application.enter(span);
    }

    fn exit(&self, span: &tracing::span::Id) {
        self.application.exit(span);
    }

    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        self.application.clone_span(id)
    }

    fn try_close(&self, id: tracing::span::Id) -> bool {
        self.application.try_close(id)
    }

    fn current_span(&self) -> tracing_core::span::Current {
        self.application.current_span()
    }
}

fn agent_error(error: &SdkError) -> ConnectionError {
    ConnectionError::Agent {
        code: i32::from(error.code),
        message: error.message.clone(),
    }
}

/// The error for an ended transport from what is known right now.
fn ended_now(watch: &ProcessWatch) -> ConnectionError {
    ConnectionError::TransportEnded {
        exit: watch.exit_info().and_then(Result::ok),
        stderr_tail: watch.stderr_tail(),
    }
}

/// The error for an ended transport. The agent's last words reach stderr as it dies, a
/// moment after its stdout closes, so wait (briefly) for the process to be gone.
async fn transport_ended(watch: &ProcessWatch) -> ConnectionError {
    if tokio::time::timeout(EXIT_REPORT_WAIT, watch.finished())
        .await
        .is_err()
    {
        tracing::debug!("the agent closed its output but is still running");
    }
    ended_now(watch)
}

/// `initialize`: Kyomi's identity, no capabilities, and a check of the version.
async fn initialize(
    connection: &ConnectionTo<Agent>,
    watch: &ProcessWatch,
) -> Result<InitializeResponse, ConnectionError> {
    tracing::debug!(method = "initialize", "sending request");
    let request = InitializeRequest::new(SUPPORTED_VERSION)
        .client_capabilities(ClientCapabilities::default())
        .client_info(Implementation::new("kyomi", CLIENT_VERSION).title("Kyomi"));
    let response = match connection.send_request(request).block_task().await {
        Ok(response) => response,
        Err(error) if is_incoming_transport_closed(&error) || is_connection_terminated(&error) => {
            return Err(transport_ended(watch).await);
        }
        Err(error) => return Err(agent_error(&error)),
    };
    if response.protocol_version != SUPPORTED_VERSION {
        return Err(ConnectionError::ProtocolMismatch {
            agent: response.protocol_version.as_u16(),
        });
    }
    Ok(response)
}

/// Answers every client request Kyomi has no handler for with `-32601` (design §6.6).
/// Notifications and responses are left to the rest of the chain.
struct RejectUnsupported;

impl HandleDispatchFrom<Agent> for RejectUnsupported {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        _connection: ConnectionTo<Agent>,
    ) -> Result<Handled<Dispatch>, SdkError> {
        match message {
            Dispatch::Request(request, responder) => {
                tracing::warn!(
                    method = request.method(),
                    "rejecting a client request Kyomi does not support"
                );
                responder.respond_with_error(SdkError::method_not_found())?;
                Ok(Handled::Yes)
            }
            other => Ok(Handled::No {
                message: other,
                retry: false,
            }),
        }
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        "RejectUnsupported"
    }
}
