// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings → MCP Connections: the workspace's connections, each member's
//! sign-in to them, and, for admins, adding, changing and deleting them.
//!
//! Names, addresses and error text can come from a remote server or another
//! member, so everything is rendered as text nodes.
//!
//! `?open={slug}` shows that connection. Sign-in links and the sign-in window's
//! return (`&sign_in=done|failed`) use it.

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
    ConfirmDialog, EmptyState, Modal, ModalSize, Select, Skeleton,
};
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
// What a row says and offers
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAction {
    SignIn,
    EnterToken,
    SignOut,
    Test,
    Edit,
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

/// The actions this person has on a connection. A shared sign-in is set by an
/// admin and replaced, never removed.
fn row_actions(
    connection: &McpSettingsConnection,
    can_manage: bool,
) -> Vec<(RowAction, &'static str)> {
    let private = connection.credential_mode == McpCredentialMode::Private;
    let stored = connection.signed_in || connection.needs_sign_in_again;
    let mut actions = Vec::new();
    if private || can_manage {
        match connection.auth_kind {
            McpAuthKind::None => {}
            McpAuthKind::Oauth => actions.push((
                RowAction::SignIn,
                if stored { "Sign in again" } else { "Sign in" },
            )),
            McpAuthKind::Bearer => actions.push((
                RowAction::EnterToken,
                if stored {
                    "Replace token"
                } else {
                    "Enter token"
                },
            )),
        }
    }
    if private && stored && connection.auth_kind != McpAuthKind::None {
        actions.push((RowAction::SignOut, "Sign out"));
    }
    actions.push((RowAction::Test, "Test"));
    if can_manage {
        actions.push((RowAction::Edit, "Edit"));
        actions.push((RowAction::Delete, "Delete"));
    }
    actions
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
            RowAction::Edit => editing.set(Some((next_opening(), Some(connection)))),
            RowAction::Delete => deleting.set(Some(connection)),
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
                                    connections.get().into_iter().map(move |c| (c, can_manage))
                                }
                                // Everything a row shows is part of the key, so
                                // it is redrawn when any of it changes.
                                key=|row| format!("{row:?}")
                                let:row
                            >
                                {
                                    let (connection, can_manage) = row;
                                    let id = connection.connection_id.clone();
                                    let result_id = id.clone();
                                    let testing_id = id.clone();
                                    let waiting = !connection.signed_in;
                                    let slug = connection.slug.clone();
                                    view! {
                                        <ConnectionRow
                                            highlighted=open.get_untracked() == Some(slug)
                                            can_manage=can_manage
                                            result=Signal::derive(move || {
                                                tests.try_get().and_then(|all| all.outcome(&result_id))
                                            })
                                            testing=Signal::derive(move || {
                                                tests.try_get().is_some_and(|all| all.running(&testing_id))
                                            })
                                            waiting=Signal::derive(move || {
                                                waiting && signing_in
                                                    .try_get()
                                                    .flatten()
                                                    .is_some_and(|(waiting_for, _)| waiting_for == id)
                                            })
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

        {move || editing.get().map(|(opening, target)| view! {
            <ConnectionDialog
                target=target
                on_close=Callback::new(move |()| editing.set(None))
                on_saved=Callback::new(move |saved| {
                    on_saved.try_run((opening, saved));
                })
            />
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

#[component]
fn ConnectionRow(
    connection: McpSettingsConnection,
    can_manage: bool,
    /// Whether the address names this connection.
    highlighted: bool,
    #[prop(into)] result: Signal<Option<McpTestOutcome>>,
    #[prop(into)] testing: Signal<bool>,
    /// A sign-in window was opened and no sign-in is stored yet.
    #[prop(into)]
    waiting: Signal<bool>,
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
    let admin_note = waiting_for_admin(&connection, can_manage);
    let class = if highlighted {
        "p-4 space-y-2 bg-secondary"
    } else {
        "p-4 space-y-2"
    };
    let buttons = row_actions(&connection, can_manage)
        .into_iter()
        .map(|(action, label)| {
            let connection = connection.clone();
            let variant = if action == RowAction::Delete {
                ButtonVariant::GhostDestructive
            } else {
                ButtonVariant::Outline
            };
            view! {
                <Button
                    variant=variant
                    size=ButtonSize::Sm
                    disabled=Signal::derive(move || action == RowAction::Test && testing.try_get().unwrap_or(false))
                    on:click=move |_| on_action.run((action, connection.clone()))
                >
                    {move || if action == RowAction::Test && testing.get() {
                        "Testing…"
                    } else {
                        label
                    }}
                </Button>
            }
        })
        .collect_view();

    view! {
        <div node_ref=row id=format!("mcp-connection-{}", connection.slug) class=class>
            <div class="flex flex-col sm:flex-row sm:items-center sm:justify-between gap-3">
                <div class="min-w-0 space-y-1">
                    <div class="flex flex-wrap items-center gap-2">
                        <span class="font-semibold text-foreground">{connection.name.clone()}</span>
                        <span class="font-mono text-xs text-muted-foreground">{connection.slug.clone()}</span>
                        <Badge variant=BadgeVariant::Secondary>{mode}</Badge>
                        <Badge variant=BadgeVariant::Outline>{status}</Badge>
                    </div>
                    <p class="text-sm text-muted-foreground break-all">{connection.endpoint.clone()}</p>
                </div>
                <div class="flex flex-wrap gap-2">{buttons}</div>
            </div>
            {admin_note.map(|note| view! { <p class="text-sm text-muted-foreground">{note}</p> })}
            <Show when=move || waiting.get()>
                <p class="text-sm text-muted-foreground">
                    "Finish signing in in the other window. If you closed it, start the sign-in again."
                </p>
            </Show>
            <div role="status">
                {move || result.get().map(|outcome| {
                    let class = match outcome {
                        McpTestOutcome::Tools(_) => "text-sm text-foreground",
                        McpTestOutcome::Failed(_) => "text-sm text-destructive break-words",
                    };
                    view! { <p class=class>{test_summary(&outcome)}</p> }
                })}
            </div>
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

/// Add a connection, or edit `target`.
#[component]
fn ConnectionDialog(
    target: Option<McpSettingsConnection>,
    on_close: Callback<()>,
    /// Still called when the dialog has gone, so it must allow for that.
    on_saved: Callback<Saved>,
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
        Some(connection) => format!("Edit {}", connection.name),
        None => "Add MCP connection".to_string(),
    };
    let target = StoredValue::new(target);
    let saving = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let warning = RwSignal::new(false);

    let settings = move || {
        let auth_kind = McpAuthKind::parse(&auth.get_untracked()).unwrap_or(McpAuthKind::None);
        // A connection without sign-in has nothing to keep private.
        let credential_mode = if auth_kind == McpAuthKind::None {
            McpCredentialMode::Shared
        } else {
            McpCredentialMode::parse(&mode.get_untracked()).unwrap_or(McpCredentialMode::Shared)
        };
        McpConnectionSettings {
            endpoint: endpoint.get_untracked().trim().to_string(),
            auth_kind,
            credential_mode,
        }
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
                        on_saved.try_run(saved);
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

    let submit = move || {
        if loaded().is_some_and(|loaded| clears_sign_ins(&loaded, &settings())) {
            warning.set(true);
        } else {
            save();
        }
    };

    let warning_title = target
        .get_value()
        .map(|c| format!("Change {}?", c.name))
        .unwrap_or_default();
    let needs_sign_in = Memo::new(move |_| {
        auth.try_get()
            .is_some_and(|kind| kind != McpAuthKind::None.as_str())
    });

    view! {
        <Modal show=Signal::derive(|| true) on_close=on_close title=title size=ModalSize::Md>
            <form
                class="space-y-4"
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
                        />
                    </div>
                </Show>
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
        <Modal show=Signal::derive(|| true) on_close=on_close title=title size=ModalSize::Md>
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
