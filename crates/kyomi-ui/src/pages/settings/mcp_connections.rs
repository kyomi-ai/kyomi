// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings → MCP Connections: the workspace's connections, each member's
//! sign-in to them, and, for admins, adding, changing and deleting them.
//!
//! Names, addresses and error text can come from a remote server or another
//! member, so everything is rendered as text nodes.
//!
//! A row offers what needs attention, Settings and, to an admin, delete. The
//! Settings dialog has the connection's fields, this person's sign-in and the
//! connection test.
//!
//! `?open={slug}` shows that connection and offers its sign-in. Sign-in links and
//! the sign-in window's return (`&sign_in=done|failed`) use it.

use std::collections::HashMap;

use kyomi_types::Permission;
use kyomi_types::mcp_connection::{
    McpAuthKind, McpConnectionSettings, McpConnectionUpdate, McpCredentialMode, NewMcpConnection,
};
use kyomi_types::mcp_connection_oauth::McpOAuthDiscovery;
use leptos::prelude::*;
use leptos_router::hooks::use_query_map;
use phosphor_leptos::{Icon, IconWeight};

use crate::components::input::INPUT_CLASS;
use crate::components::toast::toast_error;
#[cfg(target_arch = "wasm32")]
use crate::components::toast::toast_success;
use crate::components::{
    Alert, AlertVariant, Badge, BadgeVariant, Button, ButtonSize, ButtonVariant, Card,
    ConfirmDialog, EmptyState, Modal, ModalLayer, ModalSize, Select, Skeleton, Spinner,
};
use crate::pages::settings::connect_deployment::CopyButton;
use crate::query_cache::{QueryCache, use_query};
use crate::server_fns::mcp_connections::*;
use crate::utils::permissions::use_permissions;
use crate::utils::server_fn_error::plain_server_fn_message;

const QUERY: &str = "mcp_connections";

/// Shown once after a workspace's first connection: clients connected to
/// Kyomi's own `/mcp` read the tool list when they connect.
const RECONNECT_NOTICE: &str = "Already connected to Kyomi from Claude Code or another MCP \
                                client? Reconnect it to see the MCP tools.";

const SIGN_IN_FAILED: &str = "Sign-in did not finish at the other site. No account was connected.";

// ─────────────────────────────────────────────────────────────────────────────
// What a row and the Settings dialog say and offer
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RowAction {
    SignIn,
    EnterToken,
    SignOut,
    Test,
    Settings,
    Delete,
}

fn status_label(connection: &McpSettingsConnection) -> &'static str {
    if connection.auth_kind == McpAuthKind::None {
        "No sign-in needed"
    } else if connection.needs_sign_in_again {
        "Sign-in expired"
    } else if connection.signed_in {
        "Signed in"
    } else {
        "Not signed in"
    }
}

/// A missing or expired sign-in stands out.
fn status_variant(connection: &McpSettingsConnection) -> BadgeVariant {
    if connection.auth_kind != McpAuthKind::None && !connection.signed_in {
        BadgeVariant::Warning
    } else {
        BadgeVariant::Secondary
    }
}

/// Whether there is a sign-in to replace or remove, working or not.
fn has_stored_sign_in(connection: &McpSettingsConnection) -> bool {
    connection.auth_kind != McpAuthKind::None
        && (connection.signed_in || connection.needs_sign_in_again)
}

/// How this person signs the connection in, if they may. `again` words it as
/// replacing what is stored.
fn sign_in_action(
    connection: &McpSettingsConnection,
    can_manage: bool,
    again: bool,
) -> Option<(RowAction, &'static str)> {
    if connection.credential_mode != McpCredentialMode::Private && !can_manage {
        return None;
    }
    match (connection.auth_kind, again) {
        (McpAuthKind::None, _) => None,
        (McpAuthKind::Oauth, false) => Some((RowAction::SignIn, "Sign in")),
        (McpAuthKind::Oauth, true) => Some((RowAction::SignIn, "Sign in again")),
        (McpAuthKind::Bearer, false) => Some((RowAction::EnterToken, "Enter token")),
        (McpAuthKind::Bearer, true) => Some((RowAction::EnterToken, "Replace token")),
    }
}

/// The actions on a connection's row. Signing in is there when it is needed, or
/// when a link brought the person here: the server it links from may have
/// rejected a sign-in that is still stored as working.
fn row_actions(
    connection: &McpSettingsConnection,
    can_manage: bool,
    linked: bool,
) -> Vec<(RowAction, &'static str)> {
    let mut actions = Vec::new();
    if linked || !connection.signed_in {
        actions.extend(sign_in_action(
            connection,
            can_manage,
            linked && has_stored_sign_in(connection),
        ));
    }
    actions.push((RowAction::Settings, "Settings"));
    if can_manage {
        actions.push((RowAction::Delete, "Delete"));
    }
    actions
}

/// The sign-in actions in the Settings dialog. A shared sign-in is set by an
/// admin and replaced, never removed.
fn dialog_actions(
    connection: &McpSettingsConnection,
    can_manage: bool,
) -> Vec<(RowAction, &'static str)> {
    let stored = has_stored_sign_in(connection);
    let mut actions: Vec<_> = sign_in_action(connection, can_manage, stored)
        .into_iter()
        .collect();
    if stored && connection.credential_mode == McpCredentialMode::Private {
        actions.push((RowAction::SignOut, "Sign out"));
    }
    actions
}

/// The sign-in state the dialog states, for a connection that has one.
fn sign_in_summary(connection: &McpSettingsConnection) -> &'static str {
    let expired = connection.needs_sign_in_again;
    match connection.credential_mode {
        McpCredentialMode::Private if expired => "Your sign-in has expired",
        McpCredentialMode::Private if connection.signed_in => "You are signed in",
        McpCredentialMode::Private => "You are not signed in",
        McpCredentialMode::Shared if expired => "The shared sign-in has expired",
        McpCredentialMode::Shared if connection.signed_in => "The shared sign-in is set",
        McpCredentialMode::Shared => "No shared sign-in is set",
    }
}

/// What a member is told about a shared connection only an admin can sign in.
fn waiting_for_admin(connection: &McpSettingsConnection, can_manage: bool) -> Option<String> {
    (!can_manage
        && connection.credential_mode == McpCredentialMode::Shared
        && connection.auth_kind != McpAuthKind::None
        && !connection.signed_in)
        .then(|| format!("An admin must sign in to {}", connection.slug))
}

fn test_summary(outcome: &McpTestOutcome) -> String {
    match outcome {
        McpTestOutcome::Tools(1) => "1 tool available".to_string(),
        McpTestOutcome::Tools(count) => format!("{count} tools available"),
        McpTestOutcome::Failed(reason) => reason.clone(),
    }
}

/// Whether saving these settings over `loaded` clears the stored sign-ins.
fn clears_sign_ins(loaded: &McpConnectionSettings, edited: &McpConnectionSettings) -> bool {
    loaded.endpoint != edited.endpoint.trim()
        || loaded.auth_kind != edited.auth_kind
        || loaded.credential_mode != edited.credential_mode
}

/// The connection settings the form's fields stand for.
fn form_settings(endpoint: &str, auth: &str, mode: &str) -> McpConnectionSettings {
    let auth_kind = McpAuthKind::parse(auth).unwrap_or(McpAuthKind::None);
    // A connection without sign-in has nothing to keep private.
    let credential_mode = if auth_kind == McpAuthKind::None {
        McpCredentialMode::Shared
    } else {
        McpCredentialMode::parse(mode).unwrap_or(McpCredentialMode::Shared)
    };
    McpConnectionSettings {
        endpoint: endpoint.trim().to_string(),
        auth_kind,
        credential_mode,
    }
}

/// What "Test" found on each connection, or that it is still asking.
#[derive(Clone, Default)]
struct Tests {
    runs: u64,
    by_connection: HashMap<String, (u64, Option<McpTestOutcome>)>,
}

impl Tests {
    fn start(&mut self, connection_id: &str) -> u64 {
        self.runs += 1;
        self.by_connection
            .insert(connection_id.to_string(), (self.runs, None));
        self.runs
    }

    /// Keep `outcome` only if nothing forgot or restarted that run: an answer
    /// got with an earlier credential says nothing about this one.
    fn finish(&mut self, connection_id: &str, run: u64, outcome: McpTestOutcome) {
        if let Some((latest, result)) = self.by_connection.get_mut(connection_id)
            && *latest == run
        {
            *result = Some(outcome);
        }
    }

    fn forget(&mut self, connection_id: &str) {
        self.by_connection.remove(connection_id);
    }

    fn running(&self, connection_id: &str) -> bool {
        matches!(self.by_connection.get(connection_id), Some((_, None)))
    }

    fn outcome(&self, connection_id: &str) -> Option<McpTestOutcome> {
        self.by_connection
            .get(connection_id)
            .and_then(|(_, outcome)| outcome.clone())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Page
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq)]
enum ViewState {
    Loading,
    Ready,
    Failed(String),
}

#[component]
pub fn McpConnectionsPage() -> impl IntoView {
    let query = use_query(QUERY, || (), |_: ()| list_mcp_connections());
    // A Memo, so that a refetch does not remount the content and drop an open
    // dialog (see `DatasourcesPage`).
    let state = Memo::new(move |_| match query.try_get().flatten() {
        None => ViewState::Loading,
        Some(Ok(_)) => ViewState::Ready,
        Some(Err(error)) => ViewState::Failed(plain_server_fn_message(&error)),
    });

    view! {
        {move || match state.get() {
            ViewState::Loading => view! {
                <div class="p-6 space-y-4">
                    <Skeleton class="h-8 w-64"/>
                    <Skeleton class="h-24 w-full"/>
                </div>
            }.into_any(),
            ViewState::Failed(message) => view! {
                <div class="p-4 sm:p-6">
                    <Alert variant=AlertVariant::Error>{message}</Alert>
                </div>
            }.into_any(),
            ViewState::Ready => view! { <Connections query=query/> }.into_any(),
        }}
    }
}

#[component]
fn Connections(
    query: Signal<Option<Result<Vec<McpSettingsConnection>, ServerFnError>>>,
) -> impl IntoView {
    let query_cache = expect_context::<QueryCache>();
    let connections = Memo::new(move |previous: Option<&Vec<McpSettingsConnection>>| {
        match query.try_get().flatten() {
            Some(Ok(connections)) => connections,
            // Keep showing what is there while a refetch has no answer.
            _ => previous.cloned().unwrap_or_default(),
        }
    });
    let permissions = use_permissions();
    let can_manage = Memo::new(move |_| permissions.can(Permission::ManageDatasources));
    let is_empty = Memo::new(move |_| connections.try_get().is_none_or(|all| all.is_empty()));

    let params = use_query_map();
    let open = Memo::new(move |_| params.try_get().and_then(|p| p.get("open")));
    let sign_in_failed = Memo::new(move |_| {
        params.try_get().and_then(|p| p.get("sign_in")).as_deref() == Some("failed")
    });
    let unknown_open = Memo::new(move |_| {
        open.try_get().flatten().filter(|slug| {
            !connections
                .try_get()
                .is_some_and(|all| all.iter().any(|connection| &connection.slug == slug))
        })
    });

    // Dialogs. Each opening has its own number, so that a save which finishes
    // late closes only the dialog it came from.
    let openings = StoredValue::new(0_u64);
    let next_opening = move || {
        openings.update_value(|number| *number += 1);
        openings.get_value()
    };
    let editing = RwSignal::new(None::<(u64, Option<McpSettingsConnection>)>);
    let token_for = RwSignal::new(None::<(u64, McpSettingsConnection)>);
    let consent = RwSignal::new(None::<(McpSettingsConnection, McpOAuthDiscovery)>);
    let deleting = RwSignal::new(None::<McpSettingsConnection>);
    let reconnect_notice = RwSignal::new(false);

    let tests = RwSignal::new(Tests::default());
    // The connection whose sign-in window was last opened from here, and
    // whether it had a working sign-in then.
    let signing_in = RwSignal::new(None::<(String, bool)>);
    // Stops watching that window.
    #[cfg(target_arch = "wasm32")]
    let stop_watching = StoredValue::new_local(None::<Box<dyn FnOnce()>>);

    // The row a save last came from. Reading the change back redraws it, which
    // takes away the button the closing dialog had returned the focus to.
    let saved_row = StoredValue::new(None::<String>);
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |_| {
        // Every answer, not only one that changes the list: a save that changed
        // nothing shown must not leave this waiting for a later, unrelated one.
        query.track();
        if let Some(selector) = saved_row.try_update_value(Option::take).flatten() {
            request_animation_frame(move || {
                focus_if_lost(move || document().query_selector(&selector).ok().flatten());
            });
        }
    });

    // A connection deleted elsewhere takes its dialogs with it.
    Effect::new(move |_| {
        let all = connections.get();
        let gone = |id: &str| !all.iter().any(|c| c.connection_id == id);
        if editing
            .get_untracked()
            .and_then(|(_, target)| target)
            .is_some_and(|target| gone(&target.connection_id))
        {
            editing.set(None);
        }
        if token_for
            .get_untracked()
            .is_some_and(|(_, target)| gone(&target.connection_id))
        {
            token_for.set(None);
        }
    });

    let refresh = move || query_cache.invalidate(QUERY);
    // A connection's credential or settings changed. A `Callback`, so that a
    // request which outlives the page finds nothing to do.
    let changed = Callback::new(move |connection_id: String| {
        tests.try_update(|tests| tests.forget(&connection_id));
        refresh();
    });

    // The window closed with a new sign-in stored: what was found before it,
    // and the wait, are over.
    Effect::new(move |_| {
        let Some((id, was_signed_in)) = signing_in.get() else {
            return;
        };
        let signed_in = connections
            .get()
            .iter()
            .any(|c| c.connection_id == id && c.signed_in);
        if signed_in && !was_signed_in {
            signing_in.set(None);
            changed.run(id);
        }
    });

    #[cfg(target_arch = "wasm32")]
    {
        // This page is what the sign-in window comes back to. When it worked,
        // the window has nothing more to show.
        Effect::new(move |_| {
            let done = params.get().get("sign_in").as_deref() == Some("done");
            if done
                && crate::utils::oauth_popup::opener_window().is_some()
                && let Some(window) = web_sys::window()
                && let Err(error) = window.close()
            {
                leptos::logging::warn!("could not close the sign-in window: {error:?}");
            }
        });
        // A provider can cut the link between the two windows, so what the
        // sign-in did is read from the stored status on return.
        let focus = window_event_listener(leptos::ev::focus, move |_| {
            if signing_in.try_get_untracked().flatten().is_some() {
                refresh();
            }
        });
        on_cleanup(move || focus.remove());
        on_cleanup(move || {
            if let Some(stop) = stop_watching.try_update_value(Option::take).flatten() {
                stop();
            }
        });
    }

    let discover = Action::new(move |connection: &McpSettingsConnection| {
        let connection = connection.clone();
        async move {
            match discover_mcp_sign_in(connection.connection_id.clone()).await {
                Ok(discovery) => {
                    consent.try_set(Some((connection, discovery)));
                }
                Err(error) => toast_error(plain_server_fn_message(&error)),
            }
        }
    });
    let sign_out = Action::new(move |connection_id: &String| {
        let connection_id = connection_id.clone();
        async move {
            match sign_out_mcp(connection_id.clone()).await {
                Ok(()) => {
                    signing_in.try_set(None);
                    changed.try_run(connection_id);
                }
                Err(error) => toast_error(plain_server_fn_message(&error)),
            }
        }
    });
    let test = Action::new(move |(connection, run): &(McpSettingsConnection, u64)| {
        let (connection, run) = (connection.clone(), *run);
        async move {
            let outcome = test_mcp_connection(connection.slug)
                .await
                .unwrap_or_else(|error| McpTestOutcome::Failed(plain_server_fn_message(&error)));
            tests.try_update(|tests| tests.finish(&connection.connection_id, run, outcome));
            // Testing can find that a stored sign-in no longer works.
            refresh();
        }
    });
    let delete = Action::new(move |connection: &McpSettingsConnection| {
        let connection = connection.clone();
        async move {
            match delete_mcp_connection(connection.connection_id.clone()).await {
                Ok(()) => {
                    #[cfg(target_arch = "wasm32")]
                    toast_success(format!("\"{}\" deleted", connection.name));
                    changed.try_run(connection.connection_id);
                }
                Err(error) => toast_error(plain_server_fn_message(&error)),
            }
        }
    });

    let on_action = Callback::new(
        move |(action, connection): (RowAction, McpSettingsConnection)| match action {
            RowAction::SignIn => {
                discover.dispatch(connection);
            }
            RowAction::EnterToken => token_for.set(Some((next_opening(), connection))),
            RowAction::SignOut => {
                sign_out.dispatch(connection.connection_id);
            }
            RowAction::Test => {
                let mut run = 0;
                tests.update(|tests| run = tests.start(&connection.connection_id));
                test.dispatch((connection, run));
            }
            RowAction::Settings => editing.set(Some((next_opening(), Some(connection)))),
            // One delete at a time, as on the Data Sources tab.
            RowAction::Delete => {
                if !delete.pending().get_untracked() {
                    deleting.set(Some(connection));
                }
            }
        },
    );

    let confirm_delete = Callback::new(move |()| {
        let Some(connection) = deleting.get_untracked() else {
            return;
        };
        deleting.set(None);
        delete.dispatch(connection);
    });

    let continue_sign_in = Callback::new(move |()| {
        let Some((connection, discovery)) = consent.get_untracked() else {
            return;
        };
        consent.set(None);
        #[cfg(target_arch = "wasm32")]
        {
            use crate::utils::oauth_popup::{monitor_oauth_popup, open_oauth_popup};
            let url = sign_in_path(&connection, &discovery);
            let Some(popup) = open_oauth_popup(&url, "mcp") else {
                toast_error(
                    "The sign-in window was blocked. Allow pop-ups for Kyomi and try again.",
                );
                return;
            };
            let was_signed_in = connection.signed_in;
            let id = connection.connection_id;
            tests.update(|tests| tests.forget(&id));
            signing_in.set(Some((id.clone(), was_signed_in)));
            // The window closing, or the wait running out, only means the
            // status is worth reading again: neither says how sign-in went.
            if let Some(stop) = stop_watching.try_update_value(Option::take).flatten() {
                stop();
            }
            let stop = monitor_oauth_popup(
                popup,
                move || {
                    signing_in
                        .try_get_untracked()
                        .flatten()
                        .is_some_and(|(waiting_for, _)| waiting_for == id)
                },
                move |_| refresh(),
            );
            stop_watching.set_value(Some(Box::new(stop)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        drop((connection, discovery));
    });

    // The dialogs report a save here, not to themselves: it counts even when
    // the dialog was closed while the request was still out.
    let on_saved = Callback::new(move |(opening, saved): (u64, Saved)| {
        let row = editing
            .get_untracked()
            .filter(|(number, _)| *number == opening)
            .and_then(|(_, target)| target)
            .or_else(|| {
                token_for
                    .get_untracked()
                    .filter(|(number, _)| *number == opening)
                    .map(|(_, target)| target)
            })
            .map(|connection| settings_button(&connection));
        if editing
            .get_untracked()
            .is_some_and(|(number, _)| number == opening)
        {
            editing.set(None);
        }
        if token_for
            .get_untracked()
            .is_some_and(|(number, _)| number == opening)
        {
            token_for.set(None);
        }
        // A token saved from inside Settings leaves the focus in that dialog.
        if editing.get_untracked().is_none() {
            saved_row.set_value(row);
        }
        match saved {
            Saved::Created(created) => {
                if created.first_in_workspace {
                    reconnect_notice.set(true);
                }
                refresh();
            }
            Saved::Changed(connection_id) => changed.run(connection_id),
        }
    });

    let result_of =
        move |id: String| Signal::derive(move || tests.try_get().and_then(|all| all.outcome(&id)));
    let testing_of = move |id: String| {
        Signal::derive(move || tests.try_get().is_some_and(|all| all.running(&id)))
    };
    let live_of = move |id: String| {
        Signal::derive(move || {
            connections
                .try_get()
                .and_then(|all| all.into_iter().find(|c| c.connection_id == id))
        })
    };
    let deleting_of = move |id: String| {
        Signal::derive(move || {
            delete.pending().try_get().unwrap_or(false)
                && delete
                    .input()
                    .try_with(|input| {
                        input
                            .as_ref()
                            .is_some_and(|connection| connection.connection_id == id)
                    })
                    .unwrap_or(false)
        })
    };
    // A sign-in window is open and no sign-in is stored yet.
    let waiting_of = move |id: String| {
        let live = live_of(id.clone());
        Signal::derive(move || {
            live.try_get()
                .flatten()
                .is_some_and(|connection| !connection.signed_in)
                && signing_in
                    .try_get()
                    .flatten()
                    .is_some_and(|(waiting_for, _)| waiting_for == id)
        })
    };

    let add_button = move || {
        view! {
            <Button on:click=move |_| editing.set(Some((next_opening(), None)))>
                <span class="h-4 w-4 inline-flex items-center justify-center">
                    <Icon icon=phosphor_leptos::PLUS/>
                </span>
                "Add Connection"
            </Button>
        }
    };

    view! {
        <div class="p-4 sm:p-6 space-y-6">
            <div class="flex items-center justify-between gap-4">
                <div>
                    <h2 class="text-xl font-display text-foreground">"MCP Connections"</h2>
                    <p class="text-sm text-muted-foreground">
                        "Connect MCP servers so agents and charts can use them"
                    </p>
                </div>
                <Show when=move || !is_empty.get() && can_manage.get()>
                    {add_button()}
                </Show>
            </div>

            <Show when=move || sign_in_failed.get()>
                <Alert variant=AlertVariant::Error>{SIGN_IN_FAILED}</Alert>
            </Show>
            {move || unknown_open.get().map(|slug| view! {
                <Alert variant=AlertVariant::Warning>
                    {format!("No MCP connection named {slug}")}
                </Alert>
            })}
            <Show when=move || reconnect_notice.get()>
                <Alert variant=AlertVariant::Info>{RECONNECT_NOTICE}</Alert>
            </Show>

            <Card>
                <div class="p-0">
                    <Show
                        when=move || !is_empty.get()
                        fallback=move || view! {
                            <Show
                                when=move || can_manage.get()
                                fallback=|| view! {
                                    <EmptyState
                                        icon=std::sync::Arc::new(|| view! {
                                            <Icon icon=phosphor_leptos::PLUGS weight=IconWeight::Duotone size="64px"/>
                                        }.into_any())
                                        title="No MCP connections"
                                        description="Ask a workspace admin to add one"
                                    />
                                }
                            >
                                <EmptyState
                                    icon=std::sync::Arc::new(|| view! {
                                        <Icon icon=phosphor_leptos::PLUGS weight=IconWeight::Duotone size="64px"/>
                                    }.into_any())
                                    title="No MCP connections"
                                    description="Add an MCP server to let agents and charts use it"
                                    action=std::sync::Arc::new(move || add_button().into_any())
                                />
                            </Show>
                        }
                    >
                        <div class="divide-y divide-border">
                            <For
                                each=move || {
                                    let can_manage = can_manage.get();
                                    let open = open.get();
                                    connections.get().into_iter().map(move |c| {
                                        let linked = open.as_ref() == Some(&c.slug);
                                        (c, can_manage, linked)
                                    })
                                }
                                // Everything a row shows is part of the key, so
                                // it is redrawn when any of it changes.
                                key=|row| format!("{row:?}")
                                let:row
                            >
                                {
                                    let (connection, can_manage, linked) = row;
                                    let waiting = waiting_of(connection.connection_id.clone());
                                    let deleting = deleting_of(connection.connection_id.clone());
                                    view! {
                                        <ConnectionRow
                                            highlighted=linked
                                            can_manage=can_manage
                                            waiting=waiting
                                            deleting=deleting
                                            on_action=on_action
                                            connection=connection
                                        />
                                    }
                                }
                            </For>
                        </div>
                    </Show>
                </div>
            </Card>
        </div>

        {move || editing.get().map(|(opening, target)| {
            let id = target
                .as_ref()
                .map(|connection| connection.connection_id.clone())
                .unwrap_or_default();
            view! {
                <ConnectionDialog
                    target=target
                    can_manage=can_manage.get_untracked()
                    live=live_of(id.clone())
                    result=result_of(id.clone())
                    testing=testing_of(id.clone())
                    waiting=waiting_of(id)
                    confirming=Signal::derive(move || consent.try_get().flatten().is_some())
                    on_action=on_action
                    // Escape reaches this dialog while the sign-in
                    // confirmation is over it.
                    on_close=Callback::new(move |()| {
                        if consent.get_untracked().is_some() {
                            consent.set(None);
                        } else {
                            editing.set(None);
                        }
                    })
                    on_saved=on_saved
                    opening=opening
                />
            }
        })}
        {move || token_for.get().map(|(opening, connection)| view! {
            <TokenDialog
                connection=connection
                on_close=Callback::new(move |()| token_for.set(None))
                on_saved=on_saved
                opening=opening
            />
        })}
        <ConfirmDialog
            open=Signal::derive(move || consent.try_get().flatten().is_some())
            title=Signal::derive(move || {
                consent
                    .try_get()
                    .flatten()
                    .map(|(connection, _)| format!("Sign in to {}", connection.name))
                    .unwrap_or_default()
            })
            message=Signal::derive(move || {
                consent
                    .try_get()
                    .flatten()
                    .map(|(_, discovery)| consent_message(&discovery))
                    .unwrap_or_default()
            })
            confirm_text="Continue"
            destructive=false
            on_confirm=continue_sign_in
            on_cancel=Callback::new(move |()| consent.set(None))
        />
        <ConfirmDialog
            open=Signal::derive(move || deleting.try_get().flatten().is_some())
            title="Delete MCP connection?"
            message=Signal::derive(move || {
                deleting
                    .try_get()
                    .flatten()
                    .map(|connection| format!(
                        "Charts and agents that use {} will stop working. This cannot be undone.",
                        connection.name
                    ))
                    .unwrap_or_default()
            })
            confirm_text="Delete"
            on_confirm=confirm_delete
            on_cancel=Callback::new(move |()| deleting.set(None))
        />
    }
}

fn consent_message(discovery: &McpOAuthDiscovery) -> String {
    let mut message = format!("You will be sent to {}.", discovery.issuer);
    if !discovery.scopes.is_empty() {
        message.push_str(&format!(
            " Access requested: {}",
            discovery.scopes.join(", ")
        ));
    }
    message
}

/// The page the sign-in window opens: it records what the person agreed to and
/// sends them to the provider.
#[cfg(target_arch = "wasm32")]
fn sign_in_path(connection: &McpSettingsConnection, discovery: &McpOAuthDiscovery) -> String {
    let encode = |value: &str| String::from(js_sys::encode_uri_component(value));
    format!(
        "/api/v1/mcp-connections/oauth/{}/connect?issuer={}&resource={}&scope={}&mode={}",
        encode(&connection.connection_id),
        encode(&discovery.issuer),
        encode(&discovery.resource),
        encode(&discovery.scopes.join(" ")),
        connection.credential_mode.as_str(),
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// One connection
// ─────────────────────────────────────────────────────────────────────────────

/// Words for a sign-in that is under way in the other window.
const WAITING: &str =
    "Finish signing in in the other window. If you closed it, start the sign-in again.";

/// The layout of a data source row (`DatasourceRow`).
#[component]
fn ConnectionRow(
    connection: McpSettingsConnection,
    can_manage: bool,
    /// Whether the address names this connection.
    highlighted: bool,
    /// A sign-in window was opened and no sign-in is stored yet.
    #[prop(into)]
    waiting: Signal<bool>,
    /// This connection is being deleted.
    #[prop(into)]
    deleting: Signal<bool>,
    on_action: Callback<(RowAction, McpSettingsConnection)>,
) -> impl IntoView {
    let row = NodeRef::<leptos::html::Div>::new();
    if highlighted {
        Effect::new(move |_| {
            if let Some(element) = row.get() {
                element.scroll_into_view();
            }
        });
    }
    let mode = match connection.credential_mode {
        McpCredentialMode::Shared => "Shared",
        McpCredentialMode::Private => "Private",
    };
    let status = status_label(&connection);
    let status_variant = status_variant(&connection);
    let admin_note = waiting_for_admin(&connection, can_manage);
    let class = if highlighted {
        "flex flex-col sm:flex-row sm:items-center sm:justify-between p-4 gap-3 bg-secondary"
    } else {
        "flex flex-col sm:flex-row sm:items-center sm:justify-between p-4 gap-3 \
         hover:bg-muted/50 transition-colors"
    };
    let buttons = row_actions(&connection, can_manage, highlighted)
        .into_iter()
        .map(|(action, label)| {
            let described = format!("{label} {}", connection.name);
            let connection = connection.clone();
            let run = move |_| on_action.run((action, connection.clone()));
            match action {
                RowAction::Settings => view! {
                    <Button
                        variant=ButtonVariant::Outline
                        size=ButtonSize::Sm
                        attr:data-action="settings"
                        on:click=run
                    >
                        <span class="h-4 w-4 sm:mr-1 inline-flex items-center justify-center">
                            <Icon icon=phosphor_leptos::GEAR/>
                        </span>
                        <span class="sr-only sm:not-sr-only">{label}</span>
                    </Button>
                }
                .into_any(),
                RowAction::Delete => view! {
                    <Button
                        variant=ButtonVariant::GhostDestructive
                        size=ButtonSize::Icon
                        aria_label=described
                        disabled=deleting
                        on:click=run
                    >
                        {move || if deleting.get() {
                            view! { <Spinner size="h-4 w-4"/> }.into_any()
                        } else {
                            view! { <Icon icon=phosphor_leptos::TRASH/> }.into_any()
                        }}
                    </Button>
                }
                .into_any(),
                _ => view! {
                    <Button size=ButtonSize::Sm on:click=run>{label}</Button>
                }
                .into_any(),
            }
        })
        .collect_view();

    view! {
        <div node_ref=row id=format!("mcp-connection-{}", connection.slug) class=class>
            <div class="flex items-center gap-3 min-w-0">
                <span class="h-6 w-6 shrink-0 text-muted-foreground inline-flex items-center justify-center">
                    <Icon icon=phosphor_leptos::PLUGS/>
                </span>
                <div class="min-w-0">
                    <div class="flex flex-wrap items-center gap-1.5 sm:gap-2">
                        <span class="font-medium break-all">{connection.name.clone()}</span>
                        <Badge variant=BadgeVariant::Secondary class="text-xs">{mode}</Badge>
                        <Badge variant=status_variant class="text-xs">{status}</Badge>
                    </div>
                    <p class="text-xs text-muted-foreground font-mono break-all">
                        {connection.endpoint.clone()}
                    </p>
                    {admin_note.map(|note| view! {
                        <p class="text-xs text-warning-foreground mt-1">{note}</p>
                    })}
                    <Show when=move || waiting.get()>
                        <p class="text-xs text-muted-foreground mt-1">{WAITING}</p>
                    </Show>
                </div>
            </div>
            <div class="flex items-center gap-2 sm:gap-3 flex-wrap sm:flex-nowrap">{buttons}</div>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Dialogs
// ─────────────────────────────────────────────────────────────────────────────

/// What a dialog stored.
enum Saved {
    Created(McpCreated),
    /// The settings or credential of the connection with this id.
    Changed(String),
}

/// Moves focus into a dialog when it opens, and back when it closes: to what
/// had it before, or, if that was redrawn, to what `fallback` selects.
fn focus_while_open<E>(node: NodeRef<E>, fallback: Option<String>)
where
    E: leptos::html::ElementType,
    E::Output: wasm_bindgen::JsCast + Clone + 'static,
{
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let previous = send_wrapper::SendWrapper::new(
            document()
                .active_element()
                .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok()),
        );
        Effect::new(move |_| {
            if let Some(element) = node.get()
                && let Err(error) = element.unchecked_ref::<web_sys::HtmlElement>().focus()
            {
                leptos::logging::warn!("could not focus the dialog: {error:?}");
            }
        });
        on_cleanup(move || {
            let back = previous
                .take()
                .filter(|element| element.is_connected())
                .or_else(|| {
                    let selector = fallback?;
                    document()
                        .query_selector(&selector)
                        .ok()
                        .flatten()
                        .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
                });
            if let Some(element) = back
                && let Err(error) = element.focus()
            {
                leptos::logging::warn!("could not return focus: {error:?}");
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (node, fallback);
}

/// Focuses what `find` gives if the focus has fallen to the page: whatever had
/// it was removed or disabled.
#[cfg(target_arch = "wasm32")]
fn focus_if_lost(find: impl FnOnce() -> Option<web_sys::Element>) {
    use wasm_bindgen::JsCast;
    let lost = document().active_element().is_none_or(|element| {
        element.tag_name() == "BODY" || element.matches(":disabled").unwrap_or(false)
    });
    if lost
        && let Some(element) =
            find().and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
        && let Err(error) = element.focus()
    {
        leptos::logging::warn!("could not restore focus: {error:?}");
    }
}

/// Where a connection's Settings button is.
fn settings_button(connection: &McpSettingsConnection) -> String {
    format!(
        r#"#mcp-connection-{} [data-action="settings"]"#,
        connection.slug
    )
}

/// This person's sign-in to a saved connection, and the test of it.
#[component]
fn ConnectionAccess(
    /// The saved connection, with its current sign-in state.
    connection: Signal<McpSettingsConnection>,
    can_manage: bool,
    /// The form holds settings that are not saved.
    #[prop(into)]
    unsaved: Signal<bool>,
    #[prop(into)] result: Signal<Option<McpTestOutcome>>,
    #[prop(into)] testing: Signal<bool>,
    #[prop(into)] waiting: Signal<bool>,
    on_action: Callback<(RowAction, McpSettingsConnection)>,
) -> impl IntoView {
    let run = move |action| {
        if let Some(connection) = connection.try_get_untracked() {
            on_action.run((action, connection));
        }
    };
    let needs_sign_in = connection.get_untracked().auth_kind != McpAuthKind::None;
    let actions = move || {
        connection
            .try_get()
            .map(|c| dialog_actions(&c, can_manage))
            .unwrap_or_default()
    };
    view! {
        <Show when=move || needs_sign_in>
            <div class="border-t border-border pt-4 space-y-2">
                <div class="flex flex-wrap items-center justify-between gap-2">
                    <span class="text-sm text-foreground">
                        {move || connection.try_get().map(|c| sign_in_summary(&c))}
                    </span>
                    <div class="flex flex-wrap gap-2">
                        // Keyed by action, so that a button keeps the focus
                        // while its words change.
                        <For
                            each=actions
                            key=|(action, _)| *action
                            let:entry
                        >
                            {
                                let action = entry.0;
                                view! {
                                    <Button
                                        variant=ButtonVariant::Outline
                                        size=ButtonSize::Sm
                                        // Signing out does not depend on the settings.
                                        disabled=Signal::derive(move || {
                                            action != RowAction::SignOut
                                                && unsaved.try_get().unwrap_or(false)
                                        })
                                        on:click=move |_| run(action)
                                    >
                                        {move || {
                                            actions()
                                                .into_iter()
                                                .find(|(a, _)| *a == action)
                                                .map(|(_, label)| label)
                                        }}
                                    </Button>
                                }
                            }
                        </For>
                    </div>
                </div>
                {move || connection
                    .try_get()
                    .and_then(|c| waiting_for_admin(&c, can_manage))
                    .map(|note| view! { <p class="text-sm text-warning-foreground">{note}</p> })}
                <Show when=move || waiting.get()>
                    <p class="text-sm text-muted-foreground">{WAITING}</p>
                </Show>
            </div>
        </Show>
        <div class="border-t border-border pt-4 flex flex-wrap items-center justify-between gap-2">
            <div role="status" class="min-w-0">
                {move || result.get().map(|outcome| {
                    let class = match outcome {
                        McpTestOutcome::Tools(_) => "text-sm text-foreground",
                        McpTestOutcome::Failed(_) => "text-sm text-destructive break-words",
                    };
                    view! { <p class=class>{test_summary(&outcome)}</p> }
                })}
            </div>
            <Button
                variant=ButtonVariant::Outline
                size=ButtonSize::Sm
                class="ml-auto"
                disabled=Signal::derive(move || {
                    testing.try_get().unwrap_or(false) || unsaved.try_get().unwrap_or(false)
                })
                on:click=move |_| run(RowAction::Test)
            >
                {move || if testing.get() { "Testing…" } else { "Test connection" }}
            </Button>
        </div>
        <Show when=move || unsaved.get()>
            <p class="text-sm text-muted-foreground">"Save your changes first"</p>
        </Show>
    }
}

/// Add a connection, or `target`'s Settings: its fields, read-only for someone
/// who cannot manage it, this person's sign-in and the test.
#[component]
fn ConnectionDialog(
    target: Option<McpSettingsConnection>,
    can_manage: bool,
    /// `target` as the list has it now.
    #[prop(into)]
    live: Signal<Option<McpSettingsConnection>>,
    #[prop(into)] result: Signal<Option<McpTestOutcome>>,
    #[prop(into)] testing: Signal<bool>,
    #[prop(into)] waiting: Signal<bool>,
    /// The sign-in confirmation is open over this dialog.
    #[prop(into)]
    confirming: Signal<bool>,
    on_action: Callback<(RowAction, McpSettingsConnection)>,
    on_close: Callback<()>,
    /// The page's, so that it outlives the dialog.
    on_saved: Callback<(u64, Saved)>,
    opening: u64,
) -> impl IntoView {
    let initial = target.clone();
    let name = RwSignal::new(initial.as_ref().map(|c| c.name.clone()).unwrap_or_default());
    let endpoint = RwSignal::new(
        initial
            .as_ref()
            .map(|c| c.endpoint.clone())
            .unwrap_or_default(),
    );
    let auth = RwSignal::new(
        initial
            .as_ref()
            .map_or(McpAuthKind::None, |c| c.auth_kind)
            .as_str()
            .to_string(),
    );
    let mode = RwSignal::new(
        initial
            .as_ref()
            .map_or(McpCredentialMode::Shared, |c| c.credential_mode)
            .as_str()
            .to_string(),
    );
    let title = match &target {
        Some(connection) => connection.name.clone(),
        None => "Add MCP connection".to_string(),
    };
    let read_only = Signal::stored(!can_manage);
    let form = NodeRef::<leptos::html::Form>::new();
    focus_while_open(form, target.as_ref().map(settings_button));
    let target = StoredValue::new(target);
    let saving = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let warning = RwSignal::new(false);

    let settings = move || {
        form_settings(
            &endpoint.get_untracked(),
            &auth.get_untracked(),
            &mode.get_untracked(),
        )
    };
    let loaded = move || {
        target.get_value().map(|c| McpConnectionSettings {
            endpoint: c.endpoint,
            auth_kind: c.auth_kind,
            credential_mode: c.credential_mode,
        })
    };

    let store = Action::new(
        move |(name, edited, target): &(
            String,
            McpConnectionSettings,
            Option<McpSettingsConnection>,
        )| {
            let (name, edited, target) = (name.clone(), edited.clone(), target.clone());
            async move {
                let saved = match target {
                    Some(connection) => update_mcp_connection(
                        connection.connection_id.clone(),
                        McpConnectionUpdate {
                            name,
                            slug: None,
                            endpoint: edited.endpoint,
                            auth_kind: edited.auth_kind,
                            credential_mode: edited.credential_mode,
                            loaded: McpConnectionSettings {
                                endpoint: connection.endpoint,
                                auth_kind: connection.auth_kind,
                                credential_mode: connection.credential_mode,
                            },
                        },
                    )
                    .await
                    .map(|()| Saved::Changed(connection.connection_id)),
                    None => create_mcp_connection(NewMcpConnection {
                        name,
                        slug: None,
                        endpoint: edited.endpoint,
                        auth_kind: edited.auth_kind,
                        credential_mode: edited.credential_mode,
                    })
                    .await
                    .map(Saved::Created),
                };
                saving.try_set(false);
                match saved {
                    Ok(saved) => {
                        on_saved.try_run((opening, saved));
                    }
                    Err(failure) => {
                        error.try_set(Some(plain_server_fn_message(&failure)));
                    }
                }
            }
        },
    );
    let save = move || {
        saving.set(true);
        error.set(None);
        store.dispatch((name.get_untracked(), settings(), target.get_value()));
    };

    // Settings the sign-in and the test would not use yet.
    let unsaved = Memo::new(move |_| {
        let (Some(endpoint), Some(auth), Some(mode)) =
            (endpoint.try_get(), auth.try_get(), mode.try_get())
        else {
            return false;
        };
        loaded()
            .is_some_and(|loaded| clears_sign_ins(&loaded, &form_settings(&endpoint, &auth, &mode)))
    });
    // What the person was shown, with the sign-in state as it is now.
    let access = target.get_value().map(|shown| {
        Signal::derive(move || {
            let mut connection = shown.clone();
            if let Some(live) = live.try_get().flatten() {
                connection.signed_in = live.signed_in;
                connection.needs_sign_in_again = live.needs_sign_in_again;
            }
            connection
        })
    });

    let submit = move || {
        if !can_manage {
            return;
        }
        if loaded().is_some_and(|loaded| clears_sign_ins(&loaded, &settings())) {
            warning.set(true);
        } else {
            save();
        }
    };

    // Signing out, testing, saving and closing a confirmation each remove or
    // disable the button that had the focus. Without it, Escape and Tab would
    // act on the page behind the dialog.
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |_| {
        use wasm_bindgen::JsCast;
        testing.track();
        saving.track();
        warning.track();
        confirming.track();
        if let Some(access) = access {
            access.track();
        }
        request_animation_frame(move || {
            focus_if_lost(move || {
                form.try_get_untracked()
                    .flatten()
                    .map(|form| form.unchecked_ref::<web_sys::Element>().clone())
            });
        });
    });
    #[cfg(not(target_arch = "wasm32"))]
    let _ = confirming;
    // Escape reaches this dialog while its warning is over it.
    let close = Callback::new(move |()| {
        if warning.get_untracked() {
            warning.set(false);
        } else {
            on_close.run(());
        }
    });

    let warning_title = target
        .get_value()
        .map(|c| format!("Change {}?", c.name))
        .unwrap_or_default();
    let needs_sign_in = Memo::new(move |_| {
        auth.try_get()
            .is_some_and(|kind| kind != McpAuthKind::None.as_str())
    });

    view! {
        <Modal show=Signal::derive(|| true) on_close=close title=title size=ModalSize::Md>
            <form
                node_ref=form
                tabindex="-1"
                class="space-y-4 focus:outline-none"
                on:submit=move |event| {
                    event.prevent_default();
                    submit();
                }
            >
                <label class="block space-y-1">
                    <span class="text-sm font-medium text-foreground">"Name"</span>
                    <input
                        class=INPUT_CLASS
                        required
                        disabled=!can_manage
                        prop:value=move || name.get()
                        on:input=move |event| name.set(event_target_value(&event))
                    />
                </label>
                <label class="block space-y-1">
                    <span class="text-sm font-medium text-foreground">"Address"</span>
                    <input
                        class=INPUT_CLASS
                        type="url"
                        required
                        placeholder="https://example.com/mcp"
                        disabled=!can_manage
                        prop:value=move || endpoint.get()
                        on:input=move |event| endpoint.set(event_target_value(&event))
                    />
                </label>
                <div class="space-y-1">
                    <span class="text-sm font-medium text-foreground">"Authentication"</span>
                    <Select
                        value=Signal::derive(move || auth.try_get().unwrap_or_default())
                        options=Signal::derive(|| vec![
                            ("none".to_string(), "None".to_string()),
                            ("bearer".to_string(), "Token".to_string()),
                            ("oauth".to_string(), "Sign in".to_string()),
                        ])
                        on_change=move |value| auth.set(value)
                        disabled=read_only
                    />
                </div>
                <Show when=move || needs_sign_in.get()>
                    <div class="space-y-1">
                        <span class="text-sm font-medium text-foreground">"Credentials"</span>
                        <Select
                            value=Signal::derive(move || mode.try_get().unwrap_or_default())
                            options=Signal::derive(|| vec![
                                ("shared".to_string(), "Shared: everyone uses one sign-in".to_string()),
                                ("private".to_string(), "Private: each person signs in".to_string()),
                            ])
                            on_change=move |value| mode.set(value)
                            disabled=read_only
                        />
                    </div>
                </Show>
                // What a chart written by hand names the connection by.
                {target.get_value().map(|connection| view! {
                    <div class="space-y-1">
                        <span class="text-sm font-medium text-foreground">"Name in charts"</span>
                        <div class="flex items-center gap-2">
                            <code class="font-mono text-sm text-foreground break-all select-all">
                                {connection.slug.clone()}
                            </code>
                            <CopyButton text=Signal::stored(connection.slug)/>
                        </div>
                    </div>
                })}
                {access.map(|connection| view! {
                    <ConnectionAccess
                        connection=connection
                        can_manage=can_manage
                        unsaved=unsaved
                        result=result
                        testing=testing
                        waiting=waiting
                        on_action=on_action
                    />
                })}
                {move || error.get().map(|message| view! {
                    <Alert variant=AlertVariant::Error>{message}</Alert>
                })}
                <div class="flex justify-end gap-2 border-t border-border pt-4">
                    <Button variant=ButtonVariant::Outline on:click=move |_| on_close.run(())>
                        {if can_manage { "Cancel" } else { "Close" }}
                    </Button>
                    <Show when=move || can_manage>
                        <Button button_type="submit" disabled=Signal::derive(move || saving.try_get().unwrap_or(false))>
                            {move || if saving.get() { "Saving…" } else { "Save" }}
                        </Button>
                    </Show>
                </div>
            </form>
        </Modal>
        <ConfirmDialog
            open=Signal::derive(move || warning.try_get().unwrap_or(false))
            title=warning_title
            message="Stored sign-ins for this connection will be cleared. Everyone who uses it will have to sign in again."
            confirm_text="Change and clear"
            on_confirm=Callback::new(move |()| {
                warning.set(false);
                save();
            })
            on_cancel=Callback::new(move |()| warning.set(false))
        />
    }
}

#[component]
fn TokenDialog(
    connection: McpSettingsConnection,
    on_close: Callback<()>,
    /// The page's, so that it outlives the dialog.
    on_saved: Callback<(u64, Saved)>,
    opening: u64,
) -> impl IntoView {
    // Read from the field on save: a password manager or an assistive tool can
    // fill it without an input event, so no signal can be trusted to follow it.
    let field = NodeRef::<leptos::html::Input>::new();
    let saving = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let title = format!("Token for {}", connection.name);
    focus_while_open(field, Some(settings_button(&connection)));
    let connection = StoredValue::new(connection);

    let store = Action::new(
        move |(connection, value): &(McpSettingsConnection, String)| {
            let (connection, value) = (connection.clone(), value.clone());
            async move {
                let id = connection.connection_id.clone();
                let saved = set_mcp_token(
                    connection.connection_id,
                    connection.endpoint,
                    connection.credential_mode,
                    value,
                )
                .await;
                saving.try_set(false);
                match saved {
                    Ok(()) => {
                        on_saved.try_run((opening, Saved::Changed(id)));
                    }
                    Err(failure) => {
                        error.try_set(Some(plain_server_fn_message(&failure)));
                    }
                }
            }
        },
    );
    let save = move || {
        let Some(field) = field.get_untracked() else {
            return;
        };
        saving.set(true);
        error.set(None);
        store.dispatch((connection.get_value(), field.value()));
    };

    view! {
        // It opens over the Settings dialog.
        <Modal
            show=Signal::derive(|| true)
            on_close=on_close
            title=title
            size=ModalSize::Md
            layer=ModalLayer::Elevated
        >
            <form
                class="space-y-4"
                on:submit=move |event| {
                    event.prevent_default();
                    save();
                }
            >
                <label class="block space-y-1">
                    <span class="text-sm font-medium text-foreground">"Token"</span>
                    <input
                        class=INPUT_CLASS
                        type="password"
                        autocomplete="off"
                        required
                        node_ref=field
                    />
                </label>
                {move || error.get().map(|message| view! {
                    <Alert variant=AlertVariant::Error>{message}</Alert>
                })}
                <div class="flex justify-end gap-2">
                    <Button variant=ButtonVariant::Outline on:click=move |_| on_close.run(())>
                        "Cancel"
                    </Button>
                    <Button button_type="submit" disabled=Signal::derive(move || saving.try_get().unwrap_or(false))>
                        {move || if saving.get() { "Saving…" } else { "Save" }}
                    </Button>
                </div>
            </form>
        </Modal>
    }
}

#[cfg(test)]
mod tests;
