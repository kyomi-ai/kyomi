// SPDX-License-Identifier: AGPL-3.0-or-later

//! A chat's model and effort on its local agent (design §4.8): opening the
//! agent's session before the first message ("prepare"), setting a value,
//! applying the chosen values to a session, and reporting what is in use.

use kyomi_agent::local_agent::AgentOptionsRequest;
use kyomi_types::local_agent::{
    AgentChoices, AgentOptionKind, AgentOptionValue, AgentOptionsView, LocalAgentOptionsEvent,
};
use tokio::sync::oneshot;

use super::*;
use crate::connection::{EventStream, SessionEvent};
use crate::options::{config_id, options_state};

/// Whether an entry's process was only opened to show or set its options. At most
/// one such process exists that no turn, sign-in or Restart has touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Prepared {
    /// The process has done work, or the user acted on it.
    No,
    /// Opened by prepare and never used: replaceable.
    Unused,
    /// Unused, but a set holds it until the agent answers.
    Claimed,
}

/// Who an agent's option changes are sent to.
#[derive(Clone)]
pub(super) struct Owner {
    pub(super) user_id: String,
    pub(super) workspace_id: String,
}

pub(super) type OwnerCell = Arc<StdMutex<Option<Owner>>>;

/// The chat a prepare or set is for.
struct Chat {
    session_id: String,
    agent_id: String,
    owner: Owner,
    has_row: bool,
    stored: Option<AgentChoices>,
    /// What the session should have: the row's values, or for a chat with no row
    /// the values the client holds.
    chosen: AgentChoices,
}

enum Outcome {
    /// The agent's session is open. `rejected` is its message for a chosen value
    /// it refused.
    Ready {
        generation: u64,
        live: Arc<LiveAgent>,
        rejected: Option<String>,
    },
    Failed(String),
}

enum Step {
    Ready(u64, Arc<LiveAgent>),
    Start(u64, String, StartHandle),
    Open(u64, String, Arc<LiveAgent>),
    Retire(u64),
    WaitStopped(watch::Receiver<bool>),
    WaitState(watch::Receiver<ChatState>),
}

fn stopped_error() -> kyomi_core::Error {
    kyomi_core::Error::ServiceUnavailable("The agent was stopped".into())
}

fn busy_error() -> kyomi_core::Error {
    kyomi_core::Error::Conflict("The agent is busy".into())
}

/// The agent's own words for a failure, as a turn's error card shows them.
fn failure_message(host: &HostInner, agent_id: &str, error: &ConnectionError) -> String {
    let recipe = host.config.recipe(agent_id).ok();
    let name = recipe.as_ref().map_or(agent_id, |recipe| recipe.name.as_str());
    connection_failure(name, error, recipe.as_ref()).1
}

pub(super) fn live_view(live: &LiveAgent, message: Option<String>) -> AgentOptionsView {
    AgentOptionsView::Live {
        options: options_state(&live.connection.options()),
        message,
    }
}

/// Makes the session equal to the chosen values: the model if it differs, then the
/// effort if the model in use offers that level and it differs.
pub(super) async fn apply_choices(
    connection: &AcpConnection,
    session_id: &SessionId,
    chosen: &AgentChoices,
) -> Result<(), ConnectionError> {
    for kind in [AgentOptionKind::Model, AgentOptionKind::Effort] {
        let Some(wanted) = chosen.get(kind) else {
            continue;
        };
        let options = connection.options();
        let Some(id) = config_id(&options, kind) else {
            continue;
        };
        let state = options_state(&options);
        let Some(select) = state.get(kind) else {
            continue;
        };
        if select.current.value == wanted.value
            || (kind == AgentOptionKind::Effort && select.find(&wanted.value).is_none())
        {
            continue;
        }
        connection
            .set_config_option(session_id, &id, &wanted.value)
            .await?;
    }
    connection.mark_applied();
    Ok(())
}

/// Stores what the session reports for the chat, including that it offers nothing.
/// Does nothing for a chat with no row, or one another agent answers.
pub(super) async fn record_in_use(
    host: &HostInner,
    session_id: &str,
    agent_id: &str,
    connection: &AcpConnection,
) -> kyomi_core::Result<()> {
    let choices = options_state(&connection.options()).choices();
    chat_service::set_agent_options(&host.db, session_id, agent_id, &choices).await
}

pub(super) async fn send_view(
    host: &HostInner,
    session_id: &str,
    owner: &Owner,
    view: AgentOptionsView,
) {
    kyomi_auth::websocket::helpers::send_local_agent_options(
        host.ws_manager.for_workspace(&owner.workspace_id),
        &owner.user_id,
        &LocalAgentOptionsEvent {
            session_id: session_id.to_string(),
            view,
        },
    )
    .await;
}

/// Passes on, in order, what one process's agent reports about its options.
pub(super) async fn run_option_events(
    host: Arc<HostInner>,
    session_id: String,
    generation: u64,
    agent_id: String,
    connection: Arc<AcpConnection>,
    owner: OwnerCell,
    mut events: EventStream,
) {
    // The notice sent since the last prompt: an agent may stream it in pieces.
    let mut notice = (0_u64, String::new());
    while let Some(event) = events.recv().await {
        let current = host
            .lock_chats()
            .entries
            .get(&session_id)
            .is_some_and(|entry| entry.generation == generation);
        if !current {
            continue;
        }
        let message = match event {
            SessionEvent::OptionsChanged { keep } => {
                if keep
                    && let Err(error) =
                        record_in_use(&host, &session_id, &agent_id, &connection).await
                {
                    tracing::warn!(%error, %session_id, "could not store the agent's option change");
                }
                None
            }
            SessionEvent::Notice { text, requests_sent } => {
                if notice.0 != requests_sent {
                    notice = (requests_sent, String::new());
                }
                notice.1.push_str(&text);
                Some(notice.1.clone())
            }
        };
        let owner = owner.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(owner) = owner {
            let view = AgentOptionsView::Live {
                options: options_state(&connection.options()),
                message,
            };
            send_view(&host, &session_id, &owner, view).await;
        }
    }
}

/// Gives a restarted session the chat's chosen values and shows what it has. A
/// value the agent refuses is reported here and fails the next turn. Returns the
/// sign-in methods when it was refused for a sign-in.
pub(super) async fn apply_after_restart(
    host: &HostInner,
    session_id: &str,
    agent_id: &str,
    live: &Arc<LiveAgent>,
) -> Option<Vec<AuthMethodView>> {
    let acp_session_id = live.session_id()?;
    let session = match chat_service::get_session(&host.db, session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, %session_id, "could not read the restarted chat");
            return None;
        }
    };
    let owner = Owner {
        user_id: session.user_id,
        workspace_id: session.workspace_id,
    };
    live.set_owner(owner.clone());
    let mut signed_out = None;
    let applied = match chat_service::get_agent_options(&host.db, session_id).await {
        Ok(chosen) => apply_choices(
            &live.connection,
            &acp_session_id,
            &chosen.unwrap_or_default(),
        )
        .await
        .map_err(|error| {
            signed_out = sign_in_methods(host, agent_id, &error);
            failure_message(host, agent_id, &error)
        }),
        Err(error) => Err(error.to_string()),
    };
    if applied.is_err() {
        tracing::debug!(%session_id, agent_id, "the restarted agent did not take the chosen values");
    }
    send_view(host, session_id, &owner, live_view(live, applied.err())).await;
    signed_out
}

/// The sign-in methods, when the error asks for a sign-in.
fn sign_in_methods(
    host: &HostInner,
    agent_id: &str,
    error: &ConnectionError,
) -> Option<Vec<AuthMethodView>> {
    match error {
        ConnectionError::AuthRequired { auth_methods } => {
            Some(auth_method_views_for(host, agent_id, auth_methods))
        }
        _ => None,
    }
}

/// Removes the work directory an abandoned new chat's prepared process used, once
/// that process is stopped and before its entry goes (design §4.8).
pub(super) async fn remove_unused_work_dir(host: &HostInner, session_id: &str, generation: u64) {
    let unused = host
        .lock_chats()
        .entries
        .get(session_id)
        .is_some_and(|entry| entry.generation == generation && entry.prepared != Prepared::No);
    if !unused {
        return;
    }
    let _op = host.lock_session_op(session_id).await;
    match chat_service::get_session(&host.db, session_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            if let Err(error) = host.spawner.remove_work_dir(session_id).await {
                tracing::warn!(%error, %session_id, "could not remove an unused agent work directory");
            }
        }
        Err(error) => {
            tracing::warn!(%error, %session_id, "could not check for the chat of an unused agent");
        }
    }
}

async fn load_chat(host: &HostInner, request: AgentOptionsRequest) -> kyomi_core::Result<Chat> {
    let owner = Owner {
        user_id: request.user_id,
        workspace_id: request.workspace_id,
    };
    let session = chat_service::get_session(&host.db, &request.session_id).await?;
    let has_row = session.is_some();
    let (agent_id, stored, chosen) = match session {
        Some(session) => {
            let agent_id = chat_local_agent_id(host, &request.session_id, &session)
                .await?
                .ok_or_else(|| {
                    kyomi_core::Error::BadRequest("This chat does not use a local agent".into())
                })?;
            let stored = chat_service::get_agent_options(&host.db, &request.session_id).await?;
            let chosen = stored.clone().unwrap_or_default();
            (agent_id, stored, chosen)
        }
        None => (request.agent_id, None, request.held),
    };
    Ok(Chat {
        session_id: request.session_id,
        agent_id,
        owner,
        has_row,
        stored,
        chosen,
    })
}

/// The chat's live process with an open session, when nothing is changing it.
fn settled_live(host: &HostInner, chat: &Chat) -> Option<(u64, Arc<LiveAgent>)> {
    let chats = host.lock_chats();
    let entry = chats.entries.get(&chat.session_id)?;
    if !matches!(entry.state, ChatState::Idle | ChatState::Running { .. })
        || entry.agent_id != chat.agent_id
    {
        return None;
    }
    let live = entry.live.clone()?;
    (live.is_alive() && live.session_id().is_some()).then_some((entry.generation, live))
}

/// What prepare does next, decided and claimed in one critical section of the
/// registry, so two concurrent prepares leave one unused process.
fn next_step(host: &Arc<HostInner>, chat: &Chat) -> kyomi_core::Result<Step> {
    let mut replaced = Vec::new();
    let step = {
        let mut chats = host.lock_chats();
        if chats.shutting_down || chats.releases.contains_key(&chat.session_id) {
            return Err(stopped_error());
        }
        match chats.entries.get_mut(&chat.session_id) {
            None => {
                for (session_id, entry) in chats.entries.iter_mut() {
                    if entry.prepared == Prepared::Unused
                        && matches!(
                            entry.state,
                            ChatState::Idle | ChatState::Starting { run_id: None }
                        )
                    {
                        entry.set_state(ChatState::Stopping);
                        if let Some(gate) = &entry.start {
                            gate.cancel.cancel();
                        }
                        replaced.push((session_id.clone(), entry.generation));
                    }
                }
                let (generation, token, start) = insert_entry_locked(
                    &mut chats,
                    &chat.session_id,
                    &chat.agent_id,
                    ChatState::Starting { run_id: None },
                );
                if let Some(entry) = chats.entries.get_mut(&chat.session_id) {
                    entry.prepared = Prepared::Unused;
                }
                Step::Start(generation, token, start)
            }
            Some(entry) => match entry.state {
                ChatState::Stopping => Step::WaitStopped(entry.stopped.clone()),
                ChatState::Starting { .. } => Step::WaitState(entry.state_tx.subscribe()),
                ChatState::Idle | ChatState::Running { .. } => {
                    let usable = entry.agent_id == chat.agent_id
                        && entry.live.as_ref().is_some_and(|live| live.is_alive());
                    match entry.live.clone() {
                        Some(live) if usable && live.session_id().is_some() => {
                            Step::Ready(entry.generation, live)
                        }
                        Some(live) if usable && entry.state == ChatState::Idle => {
                            entry.set_state(ChatState::Starting { run_id: None });
                            Step::Open(entry.generation, entry.binding_token.clone(), live)
                        }
                        // A running turn is never stopped for its options.
                        _ if entry.state != ChatState::Idle => {
                            Step::WaitState(entry.state_tx.subscribe())
                        }
                        _ => Step::Retire(entry.generation),
                    }
                }
            },
        }
    };
    for (session_id, generation) in replaced {
        host.spawn_stop_task(&session_id, generation, false);
    }
    Ok(step)
}

/// Applies the chosen values to a session this prepare just opened and leaves
/// the entry `Idle`.
async fn finish_prepare(
    host: &HostInner,
    chat: &Chat,
    generation: u64,
    live: Arc<LiveAgent>,
) -> Outcome {
    let Some(session_id) = live.session_id() else {
        stop_entry_or_remove(host, &chat.session_id, generation).await;
        return Outcome::Failed("The agent has no open session".to_string());
    };
    let rejected = match apply_choices(&live.connection, &session_id, &chat.chosen).await {
        Ok(()) => None,
        Err(error) => {
            if host.stopped_by_host(&chat.session_id, generation) {
                return Outcome::Failed("The agent was stopped.".to_string());
            }
            if matches!(error, ConnectionError::TransportEnded { .. }) {
                stop_entry_or_remove(host, &chat.session_id, generation).await;
                return Outcome::Failed(failure_message(host, &chat.agent_id, &error));
            }
            let message = failure_message(host, &chat.agent_id, &error);
            if let Some(methods) = sign_in_methods(host, &chat.agent_id, &error)
                && !signs_in_through_process(&methods)
            {
                settle_signed_out(host, &chat.session_id, generation, &methods).await;
                return Outcome::Failed(message);
            }
            Some(message)
        }
    };
    set_entry_idle(host, &chat.session_id, generation).await;
    Outcome::Ready {
        generation,
        live,
        rejected,
    }
}

/// Opens the chat's agent session if it has none. No prompt is sent.
async fn prepare(host: &Arc<HostInner>, chat: &Chat) -> kyomi_core::Result<Outcome> {
    let agent_name = host
        .config
        .recipe(&chat.agent_id)
        .map(|recipe| recipe.name)
        .unwrap_or_else(|_| chat.agent_id.clone());
    loop {
        let op = host.lock_session_op(&chat.session_id).await;
        match next_step(host, chat)? {
            Step::Ready(generation, live) => {
                return Ok(Outcome::Ready {
                    generation,
                    live,
                    rejected: None,
                });
            }
            Step::WaitStopped(mut stopped) => {
                drop(op);
                let _ = stopped.wait_for(|stopped| *stopped).await;
            }
            Step::WaitState(state) => {
                drop(op);
                wait_starting_or_running(state).await;
            }
            Step::Retire(generation) => {
                drop(op);
                let stopped = {
                    let chats = host.lock_chats();
                    chats
                        .entries
                        .get(&chat.session_id)
                        .filter(|entry| entry.generation == generation)
                        .map(|entry| entry.stopped.clone())
                };
                host.spawn_stop_sequence(&chat.session_id, generation);
                if let Some(mut stopped) = stopped {
                    let _ = stopped.wait_for(|stopped| *stopped).await;
                }
            }
            Step::Open(generation, token, live) => {
                drop(op);
                let work_dir = match host.spawner.work_dir(&chat.session_id) {
                    Ok(dir) => dir,
                    Err(error) => {
                        stop_entry_or_remove(host, &chat.session_id, generation).await;
                        return Ok(Outcome::Failed(error.to_string()));
                    }
                };
                match live
                    .connection
                    .new_session(&work_dir, host.mcp_servers(&token))
                    .await
                {
                    Ok(response) => live.set_session_id(response.session_id),
                    Err(ConnectionError::AuthRequired { auth_methods }) => {
                        let methods = auth_method_views_for(host, &chat.agent_id, &auth_methods);
                        settle_signed_out(host, &chat.session_id, generation, &methods).await;
                        return Ok(Outcome::Failed(format!("Sign in to {agent_name}")));
                    }
                    Err(error) => {
                        stop_entry_or_remove(host, &chat.session_id, generation).await;
                        return Ok(Outcome::Failed(failure_message(host, &chat.agent_id, &error)));
                    }
                }
                live.set_owner(chat.owner.clone());
                return Ok(finish_prepare(host, chat, generation, live).await);
            }
            Step::Start(generation, token, start) => {
                let gate = Arc::clone(&start.gate);
                launch_start(
                    host,
                    &chat.session_id,
                    generation,
                    &chat.agent_id,
                    &token,
                    true,
                    start,
                );
                drop(op);
                let message = match wait_start_outcome(&gate).await {
                    Some(StartOutcome::Live(live)) => {
                        live.set_owner(chat.owner.clone());
                        return Ok(finish_prepare(host, chat, generation, live).await);
                    }
                    Some(StartOutcome::AuthRequired { methods }) => {
                        let methods = auth_method_views_for(host, &chat.agent_id, &methods);
                        settle_signed_out(host, &chat.session_id, generation, &methods).await;
                        return Ok(Outcome::Failed(format!("Sign in to {agent_name}")));
                    }
                    Some(StartOutcome::Failed { message, .. }) => message,
                    Some(StartOutcome::Stopped) | None => "The agent was stopped.".to_string(),
                };
                stop_entry_or_remove(host, &chat.session_id, generation).await;
                return Ok(Outcome::Failed(message));
            }
        }
    }
}

async fn view(
    host: Arc<HostInner>,
    request: AgentOptionsRequest,
    start: bool,
) -> kyomi_core::Result<AgentOptionsView> {
    let chat = load_chat(&host, request).await?;
    if let Some((_, live)) = settled_live(&host, &chat) {
        live.set_owner(chat.owner.clone());
        return Ok(live_view(&live, None));
    }
    if !start && let Some(choices) = chat.stored.clone() {
        return Ok(AgentOptionsView::Stored { choices });
    }
    Ok(match prepare(&host, &chat).await? {
        Outcome::Ready { live, rejected, .. } => live_view(&live, rejected),
        Outcome::Failed(message) => AgentOptionsView::Failed { message },
    })
}

async fn set(
    host: Arc<HostInner>,
    request: AgentOptionsRequest,
    kind: AgentOptionKind,
    value: String,
) -> kyomi_core::Result<AgentOptionsView> {
    let mut chat = load_chat(&host, request).await?;
    chat.chosen.set(
        kind,
        AgentOptionValue {
            name: value.clone(),
            value: value.clone(),
        },
    );
    let busy = host
        .lock_chats()
        .entries
        .get(&chat.session_id)
        .is_some_and(|entry| {
            matches!(
                entry.state,
                ChatState::Running { .. } | ChatState::Starting { .. }
            )
        });
    if busy {
        return Err(busy_error());
    }
    let (generation, live, rejected) = match prepare(&host, &chat).await? {
        Outcome::Ready {
            generation,
            live,
            rejected,
        } => (generation, live, rejected),
        Outcome::Failed(message) => return Ok(AgentOptionsView::Failed { message }),
    };
    let session_id = live.session_id().ok_or_else(stopped_error)?;
    {
        let mut chats = host.lock_chats();
        let entry = chats
            .entries
            .get_mut(&chat.session_id)
            .filter(|entry| entry.generation == generation)
            .ok_or_else(stopped_error)?;
        if entry.state != ChatState::Idle {
            return Err(busy_error());
        }
        entry.set_state(ChatState::Starting { run_id: None });
        if entry.prepared == Prepared::Unused {
            entry.prepared = Prepared::Claimed;
        }
    }
    let result = match config_id(&live.connection.options(), kind) {
        Some(id) => live
            .connection
            .set_config_option(&session_id, &id, &value)
            .await
            .map(Some),
        None => Ok(None),
    };
    let mut signed_out = None;
    let message = match result {
        Ok(Some(())) => {
            // The user's pick is what the session now has to match.
            live.connection.mark_applied();
            if chat.has_row
                && let Err(error) =
                    record_in_use(&host, &chat.session_id, &chat.agent_id, &live.connection).await
            {
                release_claim(&host, &chat.session_id, generation).await;
                return Err(error);
            }
            // A stored value the new session refused is still to be reported.
            rejected
        }
        Ok(None) => Some("The agent does not offer this option".to_string()),
        Err(error @ ConnectionError::TransportEnded { .. }) => {
            // Stop, Restart or delete ended the agent: not a failure of its own.
            if host.stopped_by_host(&chat.session_id, generation) {
                return Err(stopped_error());
            }
            stop_entry_or_remove(&host, &chat.session_id, generation).await;
            return Ok(AgentOptionsView::Failed {
                message: failure_message(&host, &chat.agent_id, &error),
            });
        }
        Err(error) => {
            signed_out = sign_in_methods(&host, &chat.agent_id, &error);
            Some(failure_message(&host, &chat.agent_id, &error))
        }
    };
    let view = live_view(&live, message);
    // One transition: an entry about to be stopped is never `Idle` first, where a
    // waiting message could claim it.
    match signed_out.filter(|methods| !signs_in_through_process(methods)) {
        Some(methods) => settle_signed_out(&host, &chat.session_id, generation, &methods).await,
        None => release_claim(&host, &chat.session_id, generation).await,
    }
    Ok(view)
}

/// Returns a claimed entry to `Idle`, replaceable again if it is still unused.
async fn release_claim(host: &HostInner, session_id: &str, generation: u64) {
    if let Some(entry) = host.lock_chats().entries.get_mut(session_id)
        && entry.generation == generation
        && entry.prepared == Prepared::Claimed
    {
        entry.prepared = Prepared::Unused;
    }
    set_entry_idle(host, session_id, generation).await;
}

/// Runs a prepare or set to its end even if the request asking for it goes away,
/// so an entry is never left claimed.
async fn detached<F>(host: &Arc<HostInner>, work: F) -> kyomi_core::Result<AgentOptionsView>
where
    F: Future<Output = kyomi_core::Result<AgentOptionsView>> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    host.spawn_task(async move {
        let _ = sender.send(work.await);
    });
    receiver.await.map_err(|_| stopped_error())?
}

pub(super) async fn agent_options(
    host: &Arc<HostInner>,
    request: AgentOptionsRequest,
    start: bool,
) -> kyomi_core::Result<AgentOptionsView> {
    detached(host, view(Arc::clone(host), request, start)).await
}

pub(super) async fn set_agent_option(
    host: &Arc<HostInner>,
    request: AgentOptionsRequest,
    kind: AgentOptionKind,
    value: String,
) -> kyomi_core::Result<AgentOptionsView> {
    detached(host, set(Arc::clone(host), request, kind, value)).await
}
