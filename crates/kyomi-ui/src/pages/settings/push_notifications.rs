// SPDX-License-Identifier: AGPL-3.0-or-later

//! Push Notifications card — whether watch alerts reach this device, and the
//! person's other devices.
//!
//! Every Push API call is in `utils/push.js`; the state shown is what that
//! reports after comparing this browser with the server.
//!
//! The card is its final size from the start: the server's settings arrive
//! with the page, the browser's support and permission are known at once, and
//! only whether this browser is one of the listed devices is filled in later,
//! in space already held for it.
//!
//! Hidden in personal mode.

use leptos::prelude::*;
use serde::Deserialize;

use crate::components::{
    Alert, AlertDescription, AlertVariant, Button, ButtonSize, ButtonVariant, Card, CardContent,
    CardDescription, CardHeader, CardTitle,
};
use crate::server_fns::push::{PushDevice, PushSettings};

/// What the card shows: the server's settings and this browser's answers.
/// After a change, `push.js`'s `loadState` reports all of it again.
#[derive(Clone, Debug, Deserialize)]
struct PushState {
    /// `None` when the server cannot send push notifications.
    public_key: Option<String>,
    #[serde(default)]
    permission: String,
    current_id: Option<i32>,
    #[serde(default, rename = "devices")]
    devices: Vec<PushDevice>,
}

/// What `push.js`'s `thisDevice` reports when the card first appears.
#[cfg(target_arch = "wasm32")]
#[derive(Deserialize)]
struct ThisDevice {
    current: Option<i32>,
    dropped: Vec<i32>,
}

/// What the person asked the card to do.
#[derive(Clone)]
enum Change {
    Enable { public_key: String },
    Disable,
    Remove { id: i32, this_device: bool },
}

#[cfg(target_arch = "wasm32")]
fn browser() -> (String, String) {
    use crate::utils::push::{permission, push_support};
    (push_support(), permission())
}

#[cfg(not(target_arch = "wasm32"))]
fn browser() -> (String, String) {
    ("unsupported".to_string(), "default".to_string())
}

#[cfg(target_arch = "wasm32")]
async fn load() -> Result<PushState, String> {
    use crate::utils::push::{error_message, load_state};
    let json = load_state().await.map_err(|e| error_message(&e))?;
    serde_json::from_str(&json.as_string().unwrap_or_default()).map_err(|e| e.to_string())
}

#[cfg(target_arch = "wasm32")]
async fn apply(change: Change) -> Result<(), String> {
    use crate::utils::push::{disable, enable, error_message, remove_device};
    match change {
        Change::Enable { public_key } => enable(&public_key).await,
        Change::Disable => disable().await,
        Change::Remove { id, this_device } => remove_device(id, this_device).await,
    }
    .map_err(|e| error_message(&e))
}

/// Push Notifications card for the Profile Settings page.
#[component]
pub fn PushNotificationsCard(settings: Result<PushSettings, String>) -> impl IntoView {
    let (support, permission) = browser();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    // Until the browser's subscription has been compared with the server.
    let checking = RwSignal::new(true);
    // Listed devices that the check found the server no longer has.
    let dropped = RwSignal::new(Vec::<i32>::new());

    let (state, load_error) = match settings {
        Ok(settings) => (
            RwSignal::new(Some(PushState {
                public_key: settings.public_key,
                permission,
                current_id: None,
                devices: settings.devices,
            })),
            None,
        ),
        Err(message) => (
            RwSignal::new(None),
            Some(format!("Could not load push notification settings: {message}")),
        ),
    };

    // Only this browser's part is filled in: the list stays as the page
    // loaded it.
    #[cfg(target_arch = "wasm32")]
    if let Some(public_key) = state.get_untracked().and_then(|s| s.public_key) {
        leptos::task::spawn_local(async move {
            use crate::utils::push::{error_message, this_device};
            let found = this_device(&public_key)
                .await
                .map_err(|e| error_message(&e))
                .and_then(|json| {
                    serde_json::from_str::<ThisDevice>(&json.as_string().unwrap_or_default())
                        .map_err(|e| e.to_string())
                });
            match found {
                Ok(found) => {
                    dropped.try_set(found.dropped);
                    state.try_update(|state| {
                        if let Some(state) = state {
                            state.current_id = found.current;
                        }
                    });
                }
                // A toast, so that the card keeps its size.
                Err(message) => crate::components::toast::toast_error(format!(
                    "Could not check this device: {message}"
                )),
            }
            checking.try_set(false);
        });
    }

    // Re-read after every change, successful or not, so the card shows what is
    // really stored rather than what was asked for.
    let run = move |change: Change| {
        busy.set(true);
        error.set(None);
        #[cfg(target_arch = "wasm32")]
        leptos::task::spawn_local(async move {
            if let Err(message) = apply(change).await {
                error.try_set(Some(message));
            }
            match load().await {
                Ok(loaded) => {
                    state.try_set(Some(loaded));
                }
                Err(message) => {
                    error.try_set(Some(format!(
                        "Could not load push notification settings: {message}"
                    )));
                }
            }
            busy.try_set(false);
        });
        // There is no browser to change outside wasm; the card is only rendered.
        #[cfg(not(target_arch = "wasm32"))]
        match change {
            Change::Enable { public_key } => drop(public_key),
            Change::Remove { id, this_device } => {
                let _ = (id, this_device);
            }
            Change::Disable => {}
        }
    };

    view! {
        <Card>
            <CardHeader>
                <CardTitle>
                    <span class="flex items-center gap-2">
                        <phosphor_leptos::Icon icon=phosphor_leptos::BELL weight=phosphor_leptos::IconWeight::Light size="20px"/>
                        "Push Notifications"
                    </span>
                </CardTitle>
                <CardDescription>
                    "Receive watch alerts even when Kyomi is not open in your browser."
                </CardDescription>
            </CardHeader>
            <CardContent>
                <div class="space-y-4">
                    {load_error.map(|msg| view! {
                        <Alert variant=AlertVariant::Error>
                            <AlertDescription>{msg}</AlertDescription>
                        </Alert>
                    })}
                    {move || error.get().map(|msg| view! {
                        <Alert variant=AlertVariant::Error>
                            <AlertDescription>{msg}</AlertDescription>
                        </Alert>
                    })}
                    {move || state.get().map(|loaded| {
                        card_body(loaded, &support, checking, dropped, busy, run)
                    })}
                </div>
            </CardContent>
        </Card>
    }
}

/// Why this browser cannot receive notifications, if it cannot.
fn unsupported_reason(support: &str) -> Option<&'static str> {
    match support {
        "ok" => None,
        "insecure" => Some(
            "Push notifications require a secure connection (HTTPS). Access Kyomi via HTTPS or localhost to enable browser alerts.",
        ),
        "ios-needs-install" => Some(
            "On iPhone and iPad, push notifications need Kyomi installed as an app: tap the Share button, then \"Add to Home Screen\", and enable them there.",
        ),
        _ => Some("Push notifications are not supported in this browser."),
    }
}

fn card_body(
    loaded: PushState,
    support: &str,
    checking: RwSignal<bool>,
    dropped: RwSignal<Vec<i32>>,
    busy: RwSignal<bool>,
    run: impl Fn(Change) + Copy + Send + Sync + 'static,
) -> AnyView {
    let Some(public_key) = loaded.public_key.clone() else {
        return view! {
            <Alert>
                <AlertDescription>
                    "Push notifications are not set up on this server."
                </AlertDescription>
            </Alert>
        }
        .into_any();
    };

    let enabled = loaded.current_id.is_some();
    let this_browser = if let Some(reason) = unsupported_reason(support) {
        view! { <Alert><AlertDescription>{reason}</AlertDescription></Alert> }.into_any()
    } else if loaded.permission == "denied" {
        view! {
            <Alert variant=AlertVariant::Warning>
                <AlertDescription>
                    "Notification permission was denied. To enable push notifications, allow notifications for this site in your browser settings."
                </AlertDescription>
            </Alert>
        }
        .into_any()
    } else {
        // Every state of this row is the same size: a short title, one
        // description and a button of fixed width.
        view! {
            <div class="flex items-center justify-between gap-4">
                <div class="min-w-0">
                    <p class="text-sm font-medium text-foreground">
                        {move || if checking.get() {
                            "This device"
                        } else if enabled {
                            "Enabled on this device"
                        } else {
                            "Enable on this device"
                        }}
                    </p>
                    <p class="text-xs text-muted-foreground">
                        "Get notified when your watches detect something."
                    </p>
                </div>
                <Button
                    variant={if enabled { ButtonVariant::Outline } else { ButtonVariant::Default }}
                    size=ButtonSize::Sm
                    class="w-28 shrink-0"
                    disabled=Signal::derive(move || {
                        busy.try_get().unwrap_or(false) || checking.try_get().unwrap_or(false)
                    })
                    on:click=move |_| {
                        run(if enabled {
                            Change::Disable
                        } else {
                            Change::Enable { public_key: public_key.clone() }
                        })
                    }
                >
                    <span class="flex items-center gap-2">
                        {if enabled {
                            view! {
                                <phosphor_leptos::Icon icon=phosphor_leptos::BELL_SLASH size="16px"/>
                                "Disable"
                            }
                            .into_any()
                        } else {
                            view! {
                                <phosphor_leptos::Icon icon=phosphor_leptos::BELL size="16px"/>
                                "Enable"
                            }
                            .into_any()
                        }}
                    </span>
                </Button>
            </div>
        }
        .into_any()
    };

    let current_id = loaded.current_id;
    let devices = (!loaded.devices.is_empty()).then(|| {
        view! {
            <div class="space-y-2 pt-3 border-t border-border">
                <p class="text-xs font-medium text-muted-foreground uppercase tracking-wide">
                    "Registered Devices"
                </p>
                {loaded
                    .devices
                    .into_iter()
                    .map(|device| device_row(device, current_id, dropped, busy, run))
                    .collect_view()}
            </div>
        }
    });

    view! {
        {this_browser}
        {devices}
    }
    .into_any()
}

fn device_row(
    device: PushDevice,
    current_id: Option<i32>,
    dropped: RwSignal<Vec<i32>>,
    busy: RwSignal<bool>,
    run: impl Fn(Change) + Copy + 'static,
) -> impl IntoView {
    let id = device.id;
    let this_device = current_id == Some(id);
    let label = device
        .device_label
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "Unknown device".to_string());
    let remove_label = format!("Remove {label}");
    let is_dropped = move || dropped.try_get().is_some_and(|ids| ids.contains(&id));
    let added = date(&device.created_at);
    let last_used = device
        .last_used_at
        .map(|at| format!(" \u{00B7} Last alert {}", date(&at)));

    view! {
        <div class="flex items-center justify-between p-3 bg-muted/50 rounded-lg">
            <div class="flex items-center gap-3 min-w-0">
                <span class="text-muted-foreground">
                    <phosphor_leptos::Icon icon=phosphor_leptos::DEVICE_MOBILE size="16px"/>
                </span>
                <div class="min-w-0">
                    // One line, so marking this device never adds another.
                    <p class="text-sm text-foreground truncate">
                        {label}
                        {this_device.then_some(" (this device)")}
                    </p>
                    <p class="text-xs text-muted-foreground truncate">
                        {move || if is_dropped() {
                            "No longer registered: the server\u{2019}s key changed".to_string()
                        } else {
                            format!("Added {added}{}", last_used.as_deref().unwrap_or_default())
                        }}
                    </p>
                </div>
            </div>
            <Button
                variant=ButtonVariant::Ghost
                size=ButtonSize::Sm
                disabled=Signal::derive(move || busy.try_get().unwrap_or(false) || is_dropped())
                aria_label=remove_label
                on:click=move |_| run(Change::Remove { id, this_device })
            >
                <span class="text-muted-foreground">
                    <phosphor_leptos::Icon icon=phosphor_leptos::TRASH size="16px"/>
                </span>
            </Button>
        </div>
    }
}

/// The calendar date of an RFC 3339 timestamp, in the viewer's locale.
fn date(timestamp: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_str(timestamp));
        String::from(date.to_locale_date_string("default", &wasm_bindgen::JsValue::UNDEFINED))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        timestamp.get(..10).unwrap_or(timestamp).to_string()
    }
}
