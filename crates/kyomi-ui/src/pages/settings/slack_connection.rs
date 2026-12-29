// SPDX-License-Identifier: AGPL-3.0-or-later

//! Slack Connection card — profile settings section for linking a Slack account.
//!
//! Replaces `apps/frontend/src/components/settings/ProfileSettings.jsx` lines 607-745.
//!
//! Gated behind `#[cfg(feature = "slack")]` at the module level (mod.rs).
//! Hidden in personal mode and when Slack is not available.

use leptos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::components::{
    Alert, AlertDescription, AlertVariant, Button, ButtonSize, ButtonVariant, Card, CardContent,
    CardDescription, CardHeader, CardTitle, ConfirmDialog, Label,
};
use crate::server_fns::slack::*;

// ─────────────────────────────────────────────────────────────────────────────
// Main card component
// ─────────────────────────────────────────────────────────────────────────────

/// What the card needs before it can be drawn, all of it from our database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackSettings {
    status: SlackStatus,
    default_channel: Option<WatchChannel>,
}

/// Load the card's settings with the rest of the Profile page, so the card is
/// there when the page is. `None` (the status could not be read) leaves the
/// card out and does not stop the rest of the page.
pub async fn load_slack_settings() -> Option<SlackSettings> {
    let status = get_slack_status().await.ok()?;
    let default_channel = if status.user_connected {
        get_default_watch_channel().await.ok()
    } else {
        None
    };
    Some(SlackSettings {
        status,
        default_channel,
    })
}

/// A saved default channel, as `(id, name)`.
type SavedChannel = (String, Option<String>);

/// The channel dropdown's `(value, label)` options. The saved channel is named
/// before Slack's list arrives, and stays when the list no longer has it.
fn dropdown_options(
    saved: Option<&SavedChannel>,
    listed: &[SlackChannel],
) -> Vec<(String, String)> {
    let mut options = vec![("none".to_string(), "No default channel".to_string())];
    if let Some((id, name)) = saved
        && !listed.iter().any(|ch| ch.channel_id == *id)
    {
        let label = name
            .as_ref()
            .map_or_else(|| id.clone(), |name| format!("#{name}"));
        options.push((id.clone(), label));
    }
    options.extend(
        listed
            .iter()
            .map(|ch| (ch.channel_id.clone(), format!("#{}", ch.channel_name))),
    );
    options
}

/// The `(id, name)` to send to the server when `value` is picked, or `None`
/// when that is what is saved already.
fn channel_to_save(
    value: &str,
    saved: Option<&SavedChannel>,
    listed: &[SlackChannel],
) -> Option<(Option<String>, Option<String>)> {
    if value == saved.map_or("none", |(id, _)| id.as_str()) {
        return None;
    }
    if value == "none" {
        return Some((None, None));
    }
    let name = listed
        .iter()
        .find(|ch| ch.channel_id == value)
        .map(|ch| ch.channel_name.clone());
    Some((Some(value.to_string()), name))
}

/// Slack Connection card for the Profile Settings page.
///
/// Displays workspace installation status, user connection status, a channel
/// selector for the default watch channel, and connect/disconnect controls.
/// The channel list comes from Slack and arrives later; its area is the same
/// size before and after.
#[component]
pub fn SlackConnectionCard(settings: SlackSettings) -> impl IntoView {
    let SlackSettings {
        status,
        default_channel,
    } = settings;
    let (error, set_error) = signal(Option::<String>::None);
    let (disconnecting, set_disconnecting) = signal(false);
    let (show_disconnect_dialog, set_show_disconnect_dialog) = signal(false);
    let (user_connected, set_user_connected) = signal(status.user_connected);
    let (slack_username, _set_slack_username) = signal(status.slack_username.clone());
    let team_name = status.slack_team_name.clone().unwrap_or_default();
    let workspace_connected = status.workspace_connected;

    // `None` until Slack has answered. Deliberately not a resource: the page
    // must not wait on Slack.
    let channels = RwSignal::new(Option::<Vec<SlackChannel>>::None);
    Effect::new(move |_| {
        if user_connected.get() {
            leptos::task::spawn_local(async move {
                let list = get_slack_channels().await.ok().unwrap_or_default();
                channels.try_set(Some(list));
            });
        }
    });

    // The saved default channel, as `(id, name)`.
    let selected = RwSignal::new(
        default_channel.and_then(|wc| wc.channel_id.map(|id| (id, wc.channel_name))),
    );
    let channel_value = Signal::derive(move || {
        selected
            .try_get()
            .flatten()
            .map(|(id, _)| id)
            .unwrap_or_else(|| "none".to_string())
    });
    let channel_options = Signal::derive(move || {
        dropdown_options(
            selected.try_get().flatten().as_ref(),
            &channels.try_get().flatten().unwrap_or_default(),
        )
    });
    let has_channels = move || {
        channels
            .try_get()
            .flatten()
            .map(|list| !list.is_empty())
    };

    // -- Connect handler --
    let connect_action = Action::new(move |_: &()| async move {
        match slack_connect().await {
            Ok(url) => {
                #[cfg(target_arch = "wasm32")]
                {
                    if let Some(window) = web_sys::window() {
                        let _ = window.location().set_href(&url);
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = url;
                }
            }
            Err(e) => {
                set_error.set(Some(e.to_string()));
            }
        }
    });

    // -- Disconnect handler --
    let disconnect_action = Action::new(move |_: &()| async move {
        set_disconnecting.set(true);
        match slack_disconnect().await {
            Ok(()) => {
                set_user_connected.set(false);
                set_error.set(None);
            }
            Err(e) => {
                set_error.set(Some(e.to_string()));
            }
        }
        set_disconnecting.set(false);
    });

    // -- Default channel save handler --
    let (saving_channel, set_saving_channel) = signal(false);
    let save_channel = move |id: Option<String>, name: Option<String>| {
        set_saving_channel.set(true);
        let set_saving = set_saving_channel;
        let set_err = set_error;
        leptos::task::spawn_local(async move {
            let saved = id.clone().map(|id| (id, name.clone()));
            match set_default_watch_channel(id, name).await {
                Ok(_) => {
                    selected.try_set(saved);
                }
                Err(e) => { set_err.try_set(Some(e.to_string())); }
            }
            set_saving.try_set(false);
        });
    };

    let on_confirm_disconnect = Callback::new(move |()| {
        set_show_disconnect_dialog.set(false);
        let _ = disconnect_action.dispatch(());
    });
    let on_cancel_disconnect = Callback::new(move |()| {
        set_show_disconnect_dialog.set(false);
    });

    let team_name_connected = team_name.clone();
    let team_name_not_connected = team_name.clone();

    view! {
        <Card>
            <CardHeader>
                <CardTitle>"Slack Connection"</CardTitle>
                <CardDescription>
                    "Link your Slack account to receive watch alerts in Slack channels."
                </CardDescription>
            </CardHeader>
            <CardContent>
                // Error alert
                {move || {
                    error.get().map(|msg| view! {
                        <Alert variant=AlertVariant::Error class="mb-4">
                            <AlertDescription>{msg}</AlertDescription>
                        </Alert>
                    })
                }}

                {if !workspace_connected {
                    // Workspace doesn't have Slack installed
                    view! {
                        <div class="flex items-start gap-3 p-4 bg-muted/50 rounded-lg">
                            <span class="h-5 w-5 text-warning-foreground mt-0.5">
                                <phosphor_leptos::Icon icon=phosphor_leptos::WARNING size="20px"/>
                            </span>
                            <div>
                                <p class="text-sm text-foreground font-medium">"Slack not installed"</p>
                                <p class="text-sm text-muted-foreground mt-1">
                                    "Ask your workspace admin to install the Kyomi Slack app in Workspace Settings."
                                </p>
                            </div>
                        </div>
                    }.into_any()
                } else {
                    // Workspace has Slack installed
                    view! {
                        <Show
                            when=move || user_connected.get()
                            fallback={
                                let team = team_name_not_connected.clone();
                                move || {
                                    let team = team.clone();
                                    view! {
                                        <div class="space-y-4">
                                            <p class="text-sm text-muted-foreground">
                                                "Connect your Slack account to send watch alerts to "
                                                <strong>{team.clone()}</strong>
                                                "."
                                            </p>
                                            <div class="space-y-2">
                                                <Button on:click=move |_| { let _ = connect_action.dispatch(()); }>
                                                    <phosphor_leptos::Icon icon=phosphor_leptos::ARROW_SQUARE_OUT size="16px"/>
                                                    "Connect with Slack"
                                                </Button>
                                                <p class="text-xs text-muted-foreground">
                                                    "Or type "
                                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs">"/kyomi connect"</code>
                                                    " in Slack"
                                                </p>
                                            </div>
                                        </div>
                                    }
                                }
                            }
                        >
                            // User is connected
                            {
                                let team = team_name_connected.clone();
                                view! {
                                    <div class="space-y-4">
                                        <div class="flex items-center gap-2">
                                            <div class="h-2 w-2 rounded-full bg-success"/>
                                            <span class="text-sm text-foreground">
                                                "Connected as "
                                                <strong>"@" {move || slack_username.get().unwrap_or_else(|| "unknown".to_string())}</strong>
                                                " in "
                                                <strong>{team.clone()}</strong>
                                            </span>
                                        </div>
                                        <p class="text-xs text-muted-foreground">
                                            "Your watches can now post alerts to Slack channels."
                                        </p>

                                        // Default Watch Channel Selector
                                        <div class="space-y-2">
                                            <Label>
                                                <span class="flex items-center gap-2">
                                                    <phosphor_leptos::Icon icon=phosphor_leptos::CHAT size="16px"/>
                                                    "Default Watch Channel"
                                                </span>
                                            </Label>

                                            <crate::components::select::Select
                                                value=channel_value
                                                options=channel_options
                                                disabled=Signal::derive(move || {
                                                    saving_channel.try_get().unwrap_or(false)
                                                        || has_channels() != Some(true)
                                                })
                                                on_change=move |value: String| {
                                                    if let Some((id, name)) = channel_to_save(
                                                        &value,
                                                        selected.get_untracked().as_ref(),
                                                        &channels.get_untracked().unwrap_or_default(),
                                                    ) {
                                                        save_channel(id, name);
                                                    }
                                                }
                                            />
                                            // All three notes share one cell, so the
                                            // cell is as tall as the longest of them
                                            // whichever one is showing.
                                            <div class="grid text-xs text-muted-foreground">
                                                <p
                                                    class="col-start-1 row-start-1 flex items-center gap-2"
                                                    class:invisible=move || has_channels().is_some()
                                                >
                                                    <span class="animate-spin h-3 w-3 border-2 border-current border-t-transparent rounded-full"/>
                                                    "Loading channels..."
                                                </p>
                                                <p
                                                    class="col-start-1 row-start-1 flex items-start gap-2"
                                                    class:invisible=move || has_channels() != Some(false)
                                                >
                                                    <span class="text-warning-foreground shrink-0">
                                                        <phosphor_leptos::Icon icon=phosphor_leptos::WARNING size="16px"/>
                                                    </span>
                                                    "Invite the Kyomi app to a Slack channel first. Then refresh this page to see available channels."
                                                </p>
                                                <p
                                                    class="col-start-1 row-start-1"
                                                    class:invisible=move || has_channels() != Some(true)
                                                >
                                                    "New watches will post alerts to this channel by default. You can override this for individual watches. If you don\u{2019}t see a channel, add the Kyomi app to it in Slack and refresh this page."
                                                </p>
                                            </div>
                                        </div>

                                        // Disconnect button
                                        {move || {
                                            view! {
                                                <Button
                                                    variant=ButtonVariant::Outline
                                                    size=ButtonSize::Sm
                                                    disabled=disconnecting.get()
                                                    on:click=move |_| set_show_disconnect_dialog.set(true)
                                                >
                                                    {if disconnecting.get() {
                                                        view! {
                                                            <span class="flex items-center gap-2">
                                                                <span class="animate-spin h-4 w-4 border-2 border-current border-t-transparent rounded-full"/>
                                                                "Disconnecting..."
                                                            </span>
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <span class="flex items-center gap-2">
                                                                <phosphor_leptos::Icon icon=phosphor_leptos::PLUGS size="16px"/>
                                                                "Disconnect"
                                                            </span>
                                                        }.into_any()
                                                    }}
                                                </Button>
                                            }
                                        }}

                                        // Confirm disconnect dialog
                                        <ConfirmDialog
                                            open=Signal::from(show_disconnect_dialog)
                                            title="Disconnect Slack?"
                                            message="This will unlink your Slack account. Watch alerts will no longer be sent to Slack channels."
                                            confirm_text="Disconnect"
                                            on_confirm=on_confirm_disconnect
                                            on_cancel=on_cancel_disconnect
                                        />
                                    </div>
                                }
                            }
                        </Show>
                    }.into_any()
                }}
            </CardContent>
        </Card>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: &str, name: &str) -> SlackChannel {
        SlackChannel {
            channel_id: id.to_string(),
            channel_name: name.to_string(),
            is_private: false,
        }
    }

    fn saved(id: &str, name: Option<&str>) -> SavedChannel {
        (id.to_string(), name.map(String::from))
    }

    fn pairs(options: &[(&str, &str)]) -> Vec<(String, String)> {
        options
            .iter()
            .map(|(value, label)| (value.to_string(), label.to_string()))
            .collect()
    }

    #[test]
    fn the_saved_channel_is_named_before_the_list_and_listed_once_after() {
        let alerts = saved("C1", Some("alerts"));
        let expected = pairs(&[("none", "No default channel"), ("C1", "#alerts")]);
        assert_eq!(dropdown_options(Some(&alerts), &[]), expected);
        assert_eq!(
            dropdown_options(Some(&alerts), &[channel("C1", "alerts")]),
            expected
        );
    }

    #[test]
    fn a_saved_channel_the_list_no_longer_has_stays_and_is_not_saved_again() {
        let gone = saved("C1", None);
        let listed = [channel("C2", "ops")];
        assert_eq!(
            dropdown_options(Some(&gone), &listed),
            pairs(&[("none", "No default channel"), ("C1", "C1"), ("C2", "#ops")])
        );
        assert_eq!(channel_to_save("C1", Some(&gone), &listed), None);
    }

    #[test]
    fn picking_another_channel_or_none_saves_it() {
        let alerts = saved("C1", Some("alerts"));
        let listed = [channel("C2", "ops")];
        assert_eq!(
            channel_to_save("C2", Some(&alerts), &listed),
            Some((Some("C2".to_string()), Some("ops".to_string())))
        );
        assert_eq!(
            channel_to_save("none", Some(&alerts), &listed),
            Some((None, None))
        );
        assert_eq!(channel_to_save("none", None, &listed), None);
    }
}
