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
//! - Kyomi advertises no `fs`/`terminal`/elicitation capabilities; only `auth.terminal` is enabled
//!   read a file or run a terminal. A client method that arrives anyway (`fs/*`,
//!   `terminal/*`, `elicitation/create`, anything else) is answered with JSON-RPC
//!   `-32601` and logged at `warn` with the method name only.
//! - **Logging rule:** protocol tracing logs method names and request ids only. This
//!   module never logs `session/new` parameters, the MCP server entries (the chat
//!   binding token travels in their `env`), the agent's environment or prompt content,
//!   and no type here derives or implements `Debug` over them.
//! - The connection holds the session's `configOptions`: the answers to
//!   `session/new` and `session/set_config_option` and the agent's
//!   `config_option_update` are applied in the order the agent sent them (design
//!   §4.8). An `agent_message_chunk` that arrives while no prompt is in flight is
//!   not a turn's text: it is reported as a [`SessionEvent::Notice`] instead.
//! - The connection does not own the process: whoever spawned the [`AgentProcess`]
//!   stops it. A connection that ends because the process died reports
//!   [`ConnectionError::TransportEnded`] with the process's last stderr output.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo as V1ConnectionTo;
use agent_client_protocol::v1::Responder;
use agent_client_protocol::v1::schema::{
    AuthCapabilities, AuthState, AuthStatusRequest, AuthStatusResponse, AuthenticateRequest,
    CancelNotification, ClientCapabilities, Implementation, InitializeRequest, InitializeResponse,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectionTo, Dispatch, Error as SdkError, ErrorCode,
    HandleDispatchFrom, Handled, is_connection_terminated, is_incoming_transport_closed,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::instrument::WithSubscriber;

use crate::process::{AgentProcess, ExitInfo, ProcessWatch};

/// The ACP message types, for the callers that build and read them.
pub use agent_client_protocol::v1::schema;
use schema::{
    AuthMethod, ContentBlock, McpServer, Meta, SessionConfigOption, SessionId, StopReason,
};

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
#[derive(Debug, Clone, thiserror::Error)]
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
    /// The JSON-RPC request id of the agent's request, as a wire string.
    pub fn request_id(&self) -> String {
        self.responder.id().to_string()
    }

    /// The agent's request: the session, the tool call and the options on offer.
    pub fn request(&self) -> &RequestPermissionRequest {
        &self.request
    }

    /// Answers with one of the offered options.
    pub fn select(
        self,
        option_id: impl Into<schema::PermissionOptionId>,
    ) -> Result<(), ConnectionError> {
        self.answer(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option_id),
        ))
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
        let Self {
            responder, watch, ..
        } = self;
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

/// Something about the session that is not part of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// The agent changed its options itself (`config_option_update`). `keep` is
    /// whether the change is the agent's own, rather than an intermediate state
    /// of a request of Kyomi's or of a session still being set up (design §4.8).
    OptionsChanged { keep: bool },
    /// Text the agent sent while no prompt was in flight, with how many requests
    /// Kyomi had sent by then: chunks with the same count are one notice.
    Notice { text: String, requests_sent: u64 },
}

/// The session's events, in the order the agent caused them.
pub type EventStream = mpsc::UnboundedReceiver<SessionEvent>;

/// What the notification handler and the response callbacks share.
#[derive(Default)]
struct SessionShared {
    options: StdMutex<Vec<SessionConfigOption>>,
    /// Prompts in flight: chunks arriving while this is zero are notices.
    prompts: AtomicUsize,
    /// Prompts and option changes ever sent, so a notice can say what it followed.
    requests_sent: AtomicU64,
    /// `session/new` and `session/set_config_option` requests in flight.
    requests: AtomicUsize,
    /// Whether the chosen values have been applied to this session once.
    applied: AtomicBool,
}

impl SessionShared {
    fn set_options(&self, options: Vec<SessionConfigOption>) {
        *self.options.lock().unwrap_or_else(|p| p.into_inner()) = options;
    }
}

/// A live ACP connection to one agent process.
pub struct AcpConnection {
    shared: Arc<SessionShared>,
    events: Option<EventStream>,
    connection: V1ConnectionTo<Agent>,
    watch: ProcessWatch,
    init: InitializeResponse,
    updates: Option<UpdateStream>,
    permissions: Option<PermissionStream>,
    stop: Option<oneshot::Sender<()>>,
    driver: Option<JoinHandle<()>>,
    ended: watch::Receiver<bool>,
    session_meta: Option<Meta>,
}

/// What the driver task reports once `initialize` is done.
type Ready = Result<(V1ConnectionTo<Agent>, InitializeResponse), ConnectionError>;

impl AcpConnection {
    /// Takes over the process's stdio, sends `initialize` and waits for the answer.
    /// Any failure leaves the process running; stopping it is the caller's job.
    pub async fn start(process: &mut AgentProcess) -> Result<Self, ConnectionError> {
        let (stdin, stdout) = process.take_stdio().ok_or(ConnectionError::StdioTaken)?;
        let watch = process.watch();
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        let shared = Arc::new(SessionShared::default());
        let notification_shared = Arc::clone(&shared);
        let (permissions_tx, permissions) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<Ready>();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (ended_tx, ended) = watch::channel(false);

        let driver_watch = watch.clone();
        let permission_watch = watch.clone();
        let driver = tokio::spawn(
            async move {
                let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
                let mut ready_tx = Some(ready_tx);
                // `Client.v1()` applies the SDK's ACP v1 guard: it rejects an `initialize`
                // response naming any other version before it reaches `initialize` below,
                // which maps that rejection to `ConnectionError::ProtocolMismatch`.
                let result = Client
                    .v1()
                    .name("kyomi")
                    .on_receive_notification(
                        async move |notification: SessionNotification, _connection| {
                            // A receiver that is gone means the caller no longer wants them.
                            match route(&notification_shared, notification) {
                                Routed::Turn(notification) => {
                                    let _ = updates_tx.send(*notification);
                                }
                                Routed::Session(event) => {
                                    let _ = events_tx.send(event);
                                }
                                Routed::Nothing => {}
                            }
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
                            if let Err(unanswered) = permissions_tx.send(PermissionRequest {
                                request,
                                responder,
                                watch: permission_watch.clone(),
                            }) {
                                // Nobody is listening: the only honest answer is "cancelled".
                                if unanswered.0.cancel().is_err() {
                                    tracing::debug!(
                                        method = "session/request_permission",
                                        "could not answer a dropped permission request"
                                    );
                                }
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
                    tracing::debug!(
                        code = i32::from(error.code),
                        "ACP connection ended with an error"
                    );
                }
                ended_tx.send_replace(true);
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
            shared,
            events: Some(events),
            connection,
            watch,
            init,
            updates: Some(updates),
            permissions: Some(permissions),
            stop: Some(stop_tx),
            driver: Some(driver),
            ended,
            session_meta: None,
        })
    }

    /// A watch that becomes `true` once the connection's driver has ended
    /// (transport closed, process gone, or [`close`](Self::close)).
    pub fn ended(&self) -> watch::Receiver<bool> {
        self.ended.clone()
    }

    /// Whether the connection driver has already ended.
    pub fn is_closed(&self) -> bool {
        *self.ended.borrow()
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

    /// The session event stream. Returns it once; later calls return `None`.
    pub fn take_events(&mut self) -> Option<EventStream> {
        self.events.take()
    }

    /// The session's options as the agent last reported them.
    pub fn options(&self) -> Vec<SessionConfigOption> {
        self.shared
            .options
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Records that the chosen values have been applied, so later changes the
    /// agent makes itself are kept (design §4.8).
    pub fn mark_applied(&self) {
        self.shared.applied.store(true, Ordering::SeqCst);
    }

    /// `session/set_config_option`. The agent's answer, the whole option list,
    /// replaces [`options`](Self::options).
    pub async fn set_config_option(
        &self,
        session_id: &SessionId,
        config_id: &str,
        value: &str,
    ) -> Result<(), ConnectionError> {
        self.shared.requests_sent.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(method = "session/set_config_option", "sending request");
        let request = SetSessionConfigOptionRequest::new(
            session_id.clone(),
            schema::SessionConfigId::new(config_id),
            schema::SessionConfigValueId::new(value),
        );
        self.shared.requests.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let (tx, rx) = oneshot::channel();
        let registered = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                let result = result.map(|response| shared.set_options(response.config_options));
                shared.requests.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(result);
                Ok(())
            });
        self.answer(registered, rx).await
    }

    /// Waits for the ordered callback of a request to report. An `auth_required`
    /// answer becomes [`ConnectionError::AuthRequired`] carrying the agent's
    /// sign-in methods: some agents open a session without a sign-in and refuse
    /// only the work in it.
    async fn answer<T>(
        &self,
        registered: Result<(), SdkError>,
        result: oneshot::Receiver<Result<T, SdkError>>,
    ) -> Result<T, ConnectionError> {
        if let Err(error) = registered {
            return Err(self.map_unsent_error(&error).await);
        }
        match result.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(match self.map_error(&error).await {
                ConnectionError::Agent { code, .. }
                    if code == i32::from(ErrorCode::AUTH_REQUIRED) =>
                {
                    ConnectionError::AuthRequired {
                        auth_methods: self.init.auth_methods.clone(),
                    }
                }
                other => other,
            }),
            // The callback was dropped: the connection ended first.
            Err(_) => Err(transport_ended(&self.watch).await),
        }
    }

    /// The permission-request stream. Returns it once; later calls return `None`.
    pub fn take_permissions(&mut self) -> Option<PermissionStream> {
        self.permissions.take()
    }

    /// Sets the `_meta` sent with every later `session/new` on this connection.
    pub fn set_session_meta(&mut self, meta: Option<Meta>) {
        self.session_meta = meta;
    }

    /// `session/new`.
    pub async fn new_session(
        &self,
        cwd: &Path,
        mcp_servers: Vec<McpServer>,
    ) -> Result<NewSessionResponse, ConnectionError> {
        tracing::debug!(method = "session/new", "sending request");
        let request = NewSessionRequest::new(cwd)
            .mcp_servers(mcp_servers)
            .meta(self.session_meta.clone());
        self.shared.requests.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let (tx, rx) = oneshot::channel();
        let registered = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                if let Ok(response) = &result {
                    shared.set_options(response.config_options.clone().unwrap_or_default());
                }
                shared.requests.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(result);
                Ok(())
            });
        self.answer(registered, rx).await
    }

    /// `auth/status`: ask whether the user still needs to sign in. Only called
    /// when the agent advertised `agentCapabilities.auth.status`; returns
    /// `None` when it did not. Agents that answer auth_required on `session/new`
    /// never reach this call.
    pub async fn auth_status(&self) -> Result<Option<AuthStatusResponse>, ConnectionError> {
        if self.init.agent_capabilities.auth.status.is_none() {
            return Ok(None);
        }
        tracing::debug!(method = "auth/status", "sending request");
        match self
            .connection
            .send_request(AuthStatusRequest::new())
            .block_task()
            .await
        {
            Ok(response) => Ok(Some(response)),
            Err(error) => Err(self.map_error(&error).await),
        }
    }

    /// Whether an `auth/status` answer says the user needs to sign in.
    pub fn auth_status_requires_sign_in(response: &AuthStatusResponse) -> bool {
        matches!(response.state, AuthState::Unauthenticated)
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
        // Raised before the request leaves and lowered in the ordered callback, so
        // every chunk the agent sends during the turn is seen as the turn's.
        self.shared.prompts.fetch_add(1, Ordering::SeqCst);
        self.shared.requests_sent.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let (tx, rx) = oneshot::channel();
        let registered = self
            .connection
            .prepare_request(request)
            .on_receiving_result(async move |result| {
                shared.prompts.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(result.map(|PromptResponse { stop_reason, .. }| stop_reason));
                Ok(())
            });
        self.answer(registered, rx).await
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

    async fn map_error(&self, error: &SdkError) -> ConnectionError {
        if error_says_ended(error) {
            return transport_ended(&self.watch).await;
        }
        agent_error(error)
    }

    /// For a request the SDK would not register, which it refuses with an unmarked
    /// internal error once the connection's tasks are gone. It never left, so the
    /// error is not an agent reply and the connection's own state can classify it.
    async fn map_unsent_error(&self, error: &SdkError) -> ConnectionError {
        if error_says_ended(error) || self.connection_ended() {
            return transport_ended(&self.watch).await;
        }
        agent_error(error)
    }

    /// For the methods that cannot wait for the process to report: the exit status and
    /// stderr are whatever is known now. A notification has no agent reply, so a send
    /// error on an ended connection is a transport failure even when the SDK did not
    /// mark it as one (a closed outgoing queue is an unmarked internal error).
    fn map_error_blocking(&self, error: &SdkError) -> ConnectionError {
        if error_says_ended(error) || self.connection_ended() {
            return ended_now(&self.watch);
        }
        agent_error(error)
    }

    /// Whether the connection itself reports that it is over. Used only for errors that
    /// cannot be an agent reply that a state check could wrongly remap: a notification
    /// send, and a request that was never registered.
    fn connection_ended(&self) -> bool {
        self.connection.termination().is_some() || self.connection.is_incoming_closed()
    }
}

/// Where one `session/update` goes.
enum Routed {
    /// To the turn that is reading the update stream.
    Turn(Box<SessionNotification>),
    /// To whoever follows the session.
    Session(SessionEvent),
    Nothing,
}

fn route(shared: &SessionShared, notification: SessionNotification) -> Routed {
    match &notification.update {
        SessionUpdate::ConfigOptionUpdate(update) => {
            shared.set_options(update.config_options.clone());
            let keep = shared.requests.load(Ordering::SeqCst) == 0
                && shared.applied.load(Ordering::SeqCst);
            Routed::Session(SessionEvent::OptionsChanged { keep })
        }
        SessionUpdate::AgentMessageChunk(chunk) if shared.prompts.load(Ordering::SeqCst) == 0 => {
            match &chunk.content {
                ContentBlock::Text(text) => {
                    Routed::Session(SessionEvent::Notice {
                        text: text.text.clone(),
                        requests_sent: shared.requests_sent.load(Ordering::SeqCst),
                    })
                }
                _ => {
                    tracing::debug!("dropped non-text agent content sent outside a turn");
                    Routed::Nothing
                }
            }
        }
        _ => Routed::Turn(Box::new(notification)),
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

/// Whether the SDK marked `error` as the connection ending: a request cut off by the
/// end of the transport, or a pending request failed when the connection terminated.
/// Only these markers classify a request error as [`ConnectionError::TransportEnded`];
/// an error the agent sent over the wire is never remapped, even if the connection
/// happens to end before the error is mapped.
fn error_says_ended(error: &SdkError) -> bool {
    is_incoming_transport_closed(error) || is_connection_terminated(error)
}

/// The error for an ended transport from what is known right now.
fn ended_now(watch: &ProcessWatch) -> ConnectionError {
    let exit = watch.exit_info().and_then(|result| match result {
        Ok(info) => Some(info),
        Err(error) => {
            tracing::debug!(%error, "could not read how the agent exited");
            None
        }
    });
    ConnectionError::TransportEnded {
        exit,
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

/// `initialize`: Kyomi's identity, `auth.terminal` for sign-in-method display, and the SDK's version check.
async fn initialize(
    connection: &V1ConnectionTo<Agent>,
    watch: &ProcessWatch,
) -> Result<InitializeResponse, ConnectionError> {
    tracing::debug!(method = "initialize", "sending request");
    // `auth.terminal: true` asks the agent to list terminal-type sign-in
    // methods in `initialize`. Kyomi never runs a terminal for the user, but it
    // shows the agent's own command with a copy button (design §3.5), so the
    // agent must include those methods. No other capability is enabled.
    let request = InitializeRequest::new(SUPPORTED_VERSION)
        .client_capabilities(
            ClientCapabilities::default().auth(AuthCapabilities::new().terminal(true)),
        )
        .client_info(Implementation::new("kyomi", CLIENT_VERSION).title("Kyomi"));
    match connection.send_request(request).block_task().await {
        Ok(response) => Ok(response),
        Err(error) if error_says_ended(&error) => Err(transport_ended(watch).await),
        Err(error) => match rejected_protocol_version(&error) {
            Some(agent) => Err(ConnectionError::ProtocolMismatch { agent }),
            None => Err(agent_error(&error)),
        },
    }
}

/// The agent version the SDK's v1 guard rejected in an `initialize` response.
///
/// With [`Client::v1`], the SDK refuses a response naming any version other than 1
/// before returning it, as `invalid_request` whose `data` names the version. It exposes
/// no typed version on that error, so this reads the two forms its compatibility layer
/// produces (agent-client-protocol 5.9, `protocol_compat.rs`): a known other version
/// ("required ACP protocol version 1 but peer negotiated N; ...") and an unknown one
/// ("unsupported ACP protocol version N; this endpoint only supports ACP protocol
/// version 1").
fn rejected_protocol_version(error: &SdkError) -> Option<u16> {
    if error.code != ErrorCode::INVALID_REQUEST {
        return None;
    }
    let data = error.data.as_ref()?.as_str()?;
    let rest = data
        .strip_prefix("required ACP protocol version 1 but peer negotiated ")
        .or_else(|| data.strip_prefix("unsupported ACP protocol version "))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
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
