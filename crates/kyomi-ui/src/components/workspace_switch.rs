// SPDX-License-Identifier: AGPL-3.0-or-later

//! Switching the active workspace, and following an alert link into the
//! workspace it names (KYO-1058).

use leptos::prelude::*;
use leptos_router::hooks::{use_location, use_query_map};

use crate::components::toast::toast_error;
use crate::server_fns::context::UserContext;
use crate::server_fns::workspace::switch_workspace;
use crate::utils::server_fn_error::plain_server_fn_message;

/// The workspace switch the person asks for, from the sidebar or the billing
/// paywall. Every page is reloaded on success so it shows the new workspace.
pub fn use_workspace_switch() -> Action<String, Result<(), ServerFnError>> {
    let switch = switch_action();
    Effect::new(move |_| match switch.value().get() {
        Some(Ok(())) => {
            #[cfg(target_arch = "wasm32")]
            if let Some(window) = web_sys::window() {
                // A leftover alert link would name the workspace just left
                // and switch straight back to it.
                let location = window.location();
                let from_alert_link = location
                    .search()
                    .ok()
                    .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
                    .is_some_and(|params| params.has("workspace"));
                match location.pathname() {
                    Ok(path) if from_alert_link => {
                        let _ = location.set_href(&path);
                    }
                    _ => {
                        let _ = location.reload();
                    }
                }
            }
        }
        Some(Err(e)) => toast_error(format!(
            "Failed to switch workspace: {}",
            plain_server_fn_message(&e)
        )),
        None => {}
    });
    switch
}

fn switch_action() -> Action<String, Result<(), ServerFnError>> {
    Action::new(|workspace_id: &String| {
        let workspace_id = workspace_id.clone();
        async move { switch_workspace(workspace_id).await }
    })
}

/// A link from an alert, push notification or watch failure email may name
/// the workspace it belongs to (`/inbox?alert=N&workspace=W` or
/// `/watches?watch=W&run=N&workspace=W`). If that is not the active
/// workspace, switch to it; the server refuses when the person is no longer
/// a member.
///
/// Mounted by `Layout` outside the billing paywall, so a link still works
/// while the workspace that happens to be active has lapsed.
#[component]
pub fn AlertLinkWorkspace() -> impl IntoView {
    let pathname = use_location().pathname;
    let query = use_query_map();
    let user_ctx = expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();
    let switch = switch_action();

    // Each link is followed once: a later change of workspace (in another
    // tab, say) must not be undone by the address this tab still shows.
    Effect::new(move |followed: Option<Option<String>>| {
        let followed = followed.flatten();
        let path = pathname.get();
        if path != "/inbox" && path != "/watches" {
            return None;
        }
        let linked = query.get().get("workspace")?;
        if followed.as_ref() == Some(&linked) {
            return followed;
        }
        let Some(Ok(ctx)) = user_ctx.get() else { return followed };
        if ctx.workspace_id.as_ref() != Some(&linked) {
            switch.dispatch(linked.clone());
        }
        Some(linked)
    });
    Effect::new(move |_| match switch.value().get() {
        Some(Ok(())) => {
            #[cfg(target_arch = "wasm32")]
            if let Some(window) = web_sys::window() {
                let _ = window.location().reload();
            }
        }
        Some(Err(e)) => {
            let what = if pathname.get_untracked() == "/watches" { "run" } else { "alert" };
            toast_error(format!(
                "That {what} is not available. {}",
                plain_server_fn_message(&e)
            ))
        }
        None => {}
    });
}
