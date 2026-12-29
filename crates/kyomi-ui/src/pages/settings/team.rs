// SPDX-License-Identifier: AGPL-3.0-or-later

//! Team management page — workspace member and invitation management.
//!
//! Replaces `apps/frontend/src/components/settings/TeamManagement.jsx`.
//! All data fetching uses server functions instead of REST API calls.

use std::sync::Arc;

use leptos::prelude::*;

use kyomi_types::Permission;

use crate::components::{
    Alert, AlertDescription, AlertTitle, AlertVariant, Badge, BadgeVariant, Button, ButtonSize,
    ButtonVariant, ConfirmDialog, EmptyState, Modal,
    ModalSize, Skeleton, Spinner, INPUT_CLASS,
};
use crate::components::select::Select;
use crate::pages::settings::connect_deployment::CopyButton;
use crate::server_fns::context::UserContext;
use crate::server_fns::team::*;
use crate::types::{
    InvitationEmailOutcome, InviteMemberResult, OwnershipTransferData, TeamInvitation, TeamMember,
};
use crate::utils::permissions::use_permissions;

// ─────────────────────────────────────────────────────────────────────────────
// Ownership derivation (KYO-240)
//
// Both the "Transfer Ownership" button guard and the pending-transfers
// section need "is the current user the workspace owner?", each computed
// from two independent fetches (`user_ctx`, `members`). Before KYO-240 this
// logic was duplicated verbatim at two call sites — one reading `.get()`
// (a synchronous reactive closure), one reading `.await` (inside a
// `Suspend` block) — with every fetch failure silently discarded via
// `.ok()`. Consolidating into these two functions fixes both problems at
// once: there is now exactly one implementation to keep correct, and a
// failed fetch is logged instead of vanishing. Fail-closed behaviour is
// byte-for-byte unchanged — `current_user_id` still degrades to `""` and
// `is_owner` still degrades to `false`.
// ─────────────────────────────────────────────────────────────────────────────

/// Extract the current user's id from a possibly-not-yet-loaded,
/// possibly-failed `UserContext` fetch. Fails closed to `""` — logs on
/// fetch failure, stays silent while merely loading. `""` is not itself
/// guaranteed to be unmatchable against a real `member.user_id`; see the
/// explicit guard in [`is_owner_from`] for the invariant that makes the
/// degraded value here still resolve to `is_owner == false`.
fn current_user_id_from(user_ctx: Option<Result<UserContext, ServerFnError>>) -> String {
    user_ctx
        .and_then(|result| {
            result
                .map_err(|e| {
                    tracing::warn!(
                        error = %e,
                        "team_page: user context fetch failed while deriving ownership, failing closed to empty user id"
                    );
                })
                .ok()
        })
        .map(|ctx| ctx.user_id.clone())
        .unwrap_or_default()
}

/// Whether `current_user_id` owns the workspace, derived from a possibly-
/// not-yet-loaded, possibly-failed members fetch. Fails closed to `false` —
/// logs on fetch failure, stays silent while merely loading. Also fails
/// closed to `false` whenever `current_user_id` is empty (the degraded
/// value `current_user_id_from` returns after its own fetch failure):
/// a member row's `user_id` is never legitimately empty, but a corrupt one
/// could be, and without this guard `"" == ""` would let it match and grant
/// ownership — the fail-*open* bug this function must not have.
fn is_owner_from(members: Option<Result<Vec<TeamMember>, ServerFnError>>, current_user_id: &str) -> bool {
    // Process the members fetch first — unconditionally — so a failed fetch
    // always logs its own diagnostic. If we checked `current_user_id` first
    // and returned early, a workspace with both a failed UserContext fetch
    // *and* a failed members fetch would only ever surface the former; the
    // latter is an independent failure and deserves its own WARN regardless
    // of whether we were going to short-circuit to `false` anyway.
    let members = members.and_then(|result| {
        result
            .map_err(|e| {
                tracing::warn!(
                    error = %e,
                    "team_page: workspace members fetch failed while deriving ownership, failing closed to false"
                );
            })
            .ok()
    });

    if current_user_id.is_empty() {
        return false;
    }

    members
        .map(|members| {
            members
                .iter()
                .any(|member| member.user_id == current_user_id && member.is_owner)
        })
        .unwrap_or(false)
}

// ─────────────────────────────────────────────────────────────────────────────
// Guard: checks the ManageTeam permission before rendering team management
// ─────────────────────────────────────────────────────────────────────────────

#[component]
pub fn TeamPage() -> impl IntoView {
    // Use the UserContext resource provided by SettingsShell — already resolved, no extra fetch.
    let user_ctx = expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();

    view! {
        <Transition>
            {move || Suspend::new(async move {
                match user_ctx.await {
                    Ok(ctx) => {
                        // `list_workspace_members`/`update_member_role`/etc. all gate on
                        // `ac.require(Permission::ManageTeam, ...)` — see server_fns/team.rs.
                        let can_manage_team = ctx.can(Permission::ManageTeam);
                        if !can_manage_team {
                            let msg = "You must be a workspace administrator to manage team members.";
                            view! {
                                <div class="p-4 sm:p-6">
                                    <Alert variant=AlertVariant::Error>
                                        <AlertTitle>"Access Denied"</AlertTitle>
                                        <AlertDescription>{msg}</AlertDescription>
                                    </Alert>
                                </div>
                            }.into_any()
                        } else {
                            view! { <TeamPageInner /> }.into_any()
                        }
                    }
                    Err(_) => view! { <TeamPageInner /> }.into_any(),
                }
            })}
        </Transition>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Inner page — only rendered when access is confirmed
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn TeamPageInner() -> impl IntoView {
    // Use the UserContext resource provided by SettingsShell — same resource, no extra fetch.
    let user_ctx = expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();

    // Single derivation of `current_user_id`, consumed by both the
    // button-visibility closure and the pending-transfers `Suspend` block
    // below. Deliberately a `Memo` (not a plain call to
    // `current_user_id_from` or a `Signal::derive`, which is an unmemoized
    // `Arc<dyn Fn>` — nothing dedupes recomputation): a `Memo` only
    // reruns its body — and therefore only re-invokes the
    // `tracing::warn!` inside `current_user_id_from` — when `user_ctx`
    // itself changes, never merely because a reactive scope that also
    // happens to read `user_ctx` reran for an unrelated reason (a
    // `members`/`transfers` refetch). Without this, one stale
    // `UserContext` failure would re-log on every subsequent team action.
    let current_user_id = Memo::new(move |_| current_user_id_from(user_ctx.get()));

    // ── Permission gate: Transfer Ownership button (KYO-231) ────────────
    // `initiate_ownership_transfer` (server_fns/team.rs) requires
    // `ac.require(Permission::TransferOwnership, ...)` server-side. Mirror
    // that here via the canonical `use_permissions()` helper instead of
    // re-deriving ownership from `members` — same pattern as
    // `sql_editor/sidebar.rs`'s `can_refresh_catalog`. Backed by the shared
    // `UserContext` resource provided by the parent Layout; this component
    // already reads that same resource via `user_ctx` above, so
    // `use_permissions` is safe here too.
    let perms = use_permissions();
    let can_transfer_ownership = Memo::new(move |_| perms.can(Permission::TransferOwnership));

    // Resources for members, invitations, transfers
    let (members_version, set_members_version) = signal(0u32);
    let (invitations_version, set_invitations_version) = signal(0u32);
    let (transfers_version, set_transfers_version) = signal(0u32);

    let members = Resource::new(
        move || members_version.get(),
        |_| list_workspace_members(),
    );
    let invitations = Resource::new(
        move || invitations_version.get(),
        |_| list_workspace_invitations(),
    );
    let transfers = Resource::new(
        move || transfers_version.get(),
        |_| list_ownership_transfers(),
    );

    // Invite modal state
    let (show_invite_modal, set_show_invite_modal) = signal(false);
    let (invite_email, set_invite_email) = signal(String::new());
    let (invite_role, set_invite_role) = signal("user".to_string());
    let (invite_result, set_invite_result) = signal(Option::<InviteMemberResult>::None);
    let (invite_error, set_invite_error) = signal(Option::<String>::None);
    // Incremented whenever the invite dialog is opened or closed, so a send
    // that finishes after the user closed the dialog cannot appear in a later
    // one.
    let (invite_epoch, set_invite_epoch) = signal(0u32);

    // Confirm dialog state
    let dialog_open = RwSignal::new(false);
    let (dialog_title, set_dialog_title) = signal(String::new());
    let (dialog_message, set_dialog_message) = signal(String::new());
    let (dialog_confirm_text, set_dialog_confirm_text) = signal("Confirm".to_string());
    let (pending_action, set_pending_action) =
        signal(Option::<PendingAction>::None);

    // Actions
    let invite_action = Action::new(move |(email, role, epoch): &(String, String, u32)| {
        let email = email.clone();
        let role = role.clone();
        let epoch = *epoch;
        async move {
            let result = invite_member(email, role).await;
            (epoch, result)
        }
    });

    let cancel_invite_action = Action::new(move |id: &String| {
        let id = id.clone();
        async move { cancel_invitation(id).await }
    });

    let update_role_action = Action::new(move |(user_id, role): &(String, String)| {
        let user_id = user_id.clone();
        let role = role.clone();
        async move { update_member_role(user_id, role).await }
    });

    let remove_action = Action::new(move |user_id: &String| {
        let user_id = user_id.clone();
        async move { remove_member(user_id).await }
    });

    let cancel_transfer_action = Action::new(move |id: &String| {
        let id = id.clone();
        async move { cancel_ownership_transfer(id).await }
    });

    // Transfer Ownership modal state
    let show_transfer_modal = RwSignal::new(false);
    let transfer_step = RwSignal::new(1u8);
    let transfer_selected_user_id = RwSignal::new(String::new());
    let transfer_confirmation = RwSignal::new(String::new());
    let transfer_error = RwSignal::new(Option::<String>::None);

    let initiate_transfer_action = Action::new(move |user_id: &String| {
        let user_id = user_id.clone();
        async move { initiate_ownership_transfer(user_id).await }
    });

    // Derived memos for transfer modal — avoids passing Resource through props
    let transfer_workspace_name = Memo::new(move |_| {
        user_ctx
            .get()
            .and_then(|r| r.ok())
            .and_then(|u| u.workspace_name)
            .unwrap_or_default()
    });
    let transfer_eligible_members = Memo::new(move |_| {
        let current_user_id = user_ctx
            .get()
            .and_then(|r| r.ok())
            .map(|u| u.user_id)
            .unwrap_or_default();
        members
            .get()
            .and_then(|r| r.ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|m| !m.is_owner && m.user_id != current_user_id)
            .collect::<Vec<TeamMember>>()
    });
    // Memo to look up selected member details for step 2 summary
    let transfer_selected_member = Memo::new(move |_| {
        let selected_id = transfer_selected_user_id.get();
        members
            .get()
            .and_then(|r| r.ok())
            .unwrap_or_default()
            .into_iter()
            .find(|m| m.user_id == selected_id)
    });

    // React to action completions — refresh relevant data
    Effect::new(move || {
        if let Some((epoch, result)) = invite_action.value().get() {
            let current = invite_epoch.get_untracked();
            match result {
                Ok(result) => {
                    set_invitations_version.update(|v| *v += 1);
                    if epoch == current && show_invite_modal.get_untracked() {
                        set_invite_error.set(None);
                        set_invite_result.set(Some(result));
                        set_invite_email.set(String::new());
                        set_invite_role.set("user".to_string());
                    }
                }
                Err(e) => {
                    if epoch == current && show_invite_modal.get_untracked() {
                        set_invite_error.set(Some(e.to_string()));
                    }
                }
            }
        }
    });

    Effect::new(move || {
        if let Some(result) = cancel_invite_action.value().get()
            && result.is_ok()
        {
            set_invitations_version.update(|v| *v += 1);
        }
    });

    Effect::new(move || {
        if let Some(result) = update_role_action.value().get()
            && result.is_ok()
        {
            set_members_version.update(|v| *v += 1);
        }
    });

    Effect::new(move || {
        if let Some(result) = remove_action.value().get()
            && result.is_ok()
        {
            set_members_version.update(|v| *v += 1);
        }
    });

    Effect::new(move || {
        if let Some(result) = cancel_transfer_action.value().get()
            && result.is_ok()
        {
            set_transfers_version.update(|v| *v += 1);
        }
    });

    Effect::new(move || {
        if let Some(result) = initiate_transfer_action.value().get() {
            match result {
                Ok(()) => {
                    show_transfer_modal.set(false);
                    transfer_step.set(1);
                    transfer_selected_user_id.set(String::new());
                    transfer_confirmation.set(String::new());
                    transfer_error.set(None);
                    set_transfers_version.update(|v| *v += 1);
                }
                Err(e) => {
                    transfer_error.set(Some(e.to_string()));
                }
            }
        }
    });

    // Confirm dialog callbacks
    let on_confirm = Callback::new(move |()| {
        dialog_open.set(false);
        if let Some(action) = pending_action.get_untracked() {
            match action {
                PendingAction::CancelInvitation(id) => {
                    cancel_invite_action.dispatch(id);
                }
                PendingAction::RemoveMember(id) => {
                    remove_action.dispatch(id);
                }
                PendingAction::CancelTransfer(id) => {
                    cancel_transfer_action.dispatch(id);
                }
            }
        }
        set_pending_action.set(None);
    });

    let on_cancel = Callback::new(move |()| {
        dialog_open.set(false);
        set_pending_action.set(None);
    });

    // Helper closures for opening confirm dialogs
    let request_cancel_invitation = move |id: String| {
        set_dialog_title.set("Cancel Invitation?".to_string());
        set_dialog_message.set("Are you sure you want to cancel this invitation?".to_string());
        set_dialog_confirm_text.set("Cancel Invitation".to_string());
        set_pending_action.set(Some(PendingAction::CancelInvitation(id)));
        dialog_open.set(true);
    };

    let request_remove_member = move |id: String| {
        set_dialog_title.set("Remove Team Member?".to_string());
        set_dialog_message.set(
            "Are you sure you want to remove this member from the workspace?".to_string(),
        );
        set_dialog_confirm_text.set("Remove Member".to_string());
        set_pending_action.set(Some(PendingAction::RemoveMember(id)));
        dialog_open.set(true);
    };

    let request_cancel_transfer = move |id: String| {
        set_dialog_title.set("Cancel Ownership Transfer?".to_string());
        set_dialog_message.set(
            "Are you sure you want to cancel this ownership transfer request?".to_string(),
        );
        set_dialog_confirm_text.set("Cancel Transfer".to_string());
        set_pending_action.set(Some(PendingAction::CancelTransfer(id)));
        dialog_open.set(true);
    };

    // Modal close handler
    let on_close_modal = Callback::new(move |()| {
        // The request already saves the invitation before waiting on the mail
        // server, so closing now would hide whether the email went out while
        // the invitation still exists. Wait for the outcome.
        if invite_result.get_untracked().is_none() && invite_action.pending().get_untracked() {
            return;
        }
        set_show_invite_modal.set(false);
        set_invite_email.set(String::new());
        set_invite_role.set("user".to_string());
        set_invite_result.set(None);
        set_invite_error.set(None);
        set_invite_epoch.update(|epoch| *epoch += 1);
    });

    // Modal footer — extracted to avoid type issues in view! macro
    let modal_footer: Arc<dyn Fn() -> AnyView + Send + Sync> = Arc::new(move || {
        view! {
            {move || {
                if invite_result.get().is_some() {
                    view! {
                        <Button
                            variant=ButtonVariant::Default
                            on:click=move |_| on_close_modal.run(())
                        >
                            "Done"
                        </Button>
                    }.into_any()
                } else {
                    let sending = invite_action.pending();
                    let send_disabled = Signal::derive(move || {
                        let email_empty = invite_email
                            .try_get()
                            .map(|email| email.trim().is_empty())
                            .unwrap_or(true);
                        let pending = sending.try_get().unwrap_or(true);
                        email_empty || pending
                    });
                    view! {
                        <Button
                            variant=ButtonVariant::Outline
                            disabled=sending
                            on:click=move |_| on_close_modal.run(())
                        >
                            "Cancel"
                        </Button>
                        <Button
                            variant=ButtonVariant::Default
                            class="min-w-[9.5rem]"
                            disabled=send_disabled
                            on:click=move |_| {
                                if sending.get_untracked() {
                                    return;
                                }
                                let e = invite_email.get_untracked().trim().to_string();
                                let r = invite_role.get_untracked();
                                if !e.is_empty() {
                                    let epoch = invite_epoch.get_untracked();
                                    set_invite_error.set(None);
                                    invite_action.dispatch((e, r, epoch));
                                }
                            }
                        >
                            {move || {
                                if sending.get() {
                                    view! {
                                        <Spinner size="h-3 w-3"/>
                                        "Sending..."
                                    }.into_any()
                                } else {
                                    view! { "Send Invitation" }.into_any()
                                }
                            }}
                        </Button>
                    }.into_any()
                }
            }}
        }.into_any()
    });

    view! {
        <div class="p-4 sm:p-6">
            // Header
            <div class="flex flex-col sm:flex-row sm:justify-between sm:items-center gap-4 mb-6">
                <div class="min-w-0">
                    <h2 class="text-lg sm:text-xl font-display text-foreground mb-1 sm:mb-2">
                        "Team Members"
                    </h2>
                    <p class="text-xs sm:text-sm text-muted-foreground">
                        "Invite team members to collaborate."
                    </p>
                </div>
                <div class="flex gap-2 flex-shrink-0">
                    // Transfer Ownership button — visible only to holders of
                    // TransferOwnership (KYO-231), read via `can_transfer_ownership`.
                    {move || {
                        if can_transfer_ownership.get() {
                            view! {
                                <Button
                                    variant=ButtonVariant::Outline
                                    attr:title="Transfer Ownership"
                                    on:click=move |_| {
                                        transfer_step.set(1);
                                        transfer_selected_user_id.set(String::new());
                                        transfer_confirmation.set(String::new());
                                        transfer_error.set(None);
                                        show_transfer_modal.set(true);
                                    }
                                >
                                    <span class="inline-flex items-center gap-0 sm:gap-2">
                                        <span class="inline-flex">
                                            <phosphor_leptos::Icon icon=phosphor_leptos::ARROWS_LEFT_RIGHT size="16px"/>
                                        </span>
                                        <span class="hidden sm:inline">"Transfer Ownership"</span>
                                    </span>
                                </Button>
                            }.into_any()
                        } else {
                            view! { <span></span> }.into_any()
                        }
                    }}
                    <Button
                        variant=ButtonVariant::Default
                        on:click=move |_| {
                            set_invite_result.set(None);
                            set_invite_error.set(None);
                            set_invite_epoch.update(|epoch| *epoch += 1);
                            set_show_invite_modal.set(true);
                        }
                        attr:title="Invite Member"
                    >
                        <span class="inline-flex items-center gap-0 sm:gap-2">
                            <span class="inline-flex">
                                <phosphor_leptos::Icon icon=phosphor_leptos::USER_PLUS size="16px"/>
                            </span>
                            <span class="hidden sm:inline">"Invite Member"</span>
                        </span>
                    </Button>
                </div>
            </div>

            // Pending Invitations
            <div class="mb-6">
                <h3 class="text-base sm:text-lg font-semibold text-foreground mb-4">
                    "Pending Invitations"
                </h3>
                <Transition fallback=move || view! {
                    <div class="space-y-3">
                        <Skeleton class="h-14 w-full"/>
                        <Skeleton class="h-14 w-full"/>
                        <Skeleton class="h-14 w-full"/>
                    </div>
                }>
                    {move || Suspend::new(async move {
                        match invitations.await {
                            Ok(invs) if invs.is_empty() => {
                                view! {
                                    <EmptyState
                                        title="No pending invitations"
                                        description="Invitations you send will appear here"
                                        class="border-2 border-dashed bg-muted"
                                    />
                                }.into_any()
                            },
                            Ok(invs) => {
                                view! {
                                    <div class="space-y-3">
                                        {invs.into_iter().map(|inv| {
                                            view! { <InvitationRow invitation=inv on_cancel=request_cancel_invitation/> }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            },
                            Err(e) => {
                                let msg = e.to_string();
                                view! {
                                    <p class="text-error-foreground text-sm">{msg}</p>
                                }.into_any()
                            },
                        }
                    })}
                </Transition>
            </div>

            // Pending Ownership Transfers
            <Transition fallback=|| ()>
                {move || Suspend::new(async move {
                    // Still await `user_ctx` — unchanged suspense-gating
                    // timing from before this fix, this block still waits
                    // for it to resolve like `members`/`transfers` below.
                    // But the value comes from the `current_user_id` memo,
                    // not from calling `current_user_id_from` again here:
                    // that's what stops this block's own `members`- and
                    // `transfers`-driven re-entry from re-triggering the
                    // diagnostic log for an unchanged `user_ctx` failure.
                    let _ = user_ctx.await;
                    let current_user_id = current_user_id.get_untracked();
                    let is_owner = is_owner_from(Some(members.await), &current_user_id);

                    match transfers.await {
                        Ok(t) if !t.is_empty() => {
                            let title = if is_owner {
                                "Pending Ownership Transfers"
                            } else {
                                "Ownership Transfer Offers"
                            };
                            view! {
                                <div class="mb-6">
                                    <h3 class="text-lg font-semibold text-foreground mb-4">{title}</h3>
                                    <div class="space-y-4">
                                        {t.into_iter().map(|transfer| {
                                            view! { <TransferRow transfer=transfer on_cancel=request_cancel_transfer/> }
                                        }).collect_view()}
                                    </div>
                                </div>
                            }.into_any()
                        },
                        _ => view! { <span></span> }.into_any(),
                    }
                })}
            </Transition>

            // Workspace Members
            <div class="mb-6">
                <h3 class="text-base sm:text-lg font-semibold text-foreground mb-4">
                    "Workspace Members"
                </h3>
                <Transition fallback=move || view! {
                    <div class="space-y-3">
                        <Skeleton class="h-14 w-full"/>
                        <Skeleton class="h-14 w-full"/>
                        <Skeleton class="h-14 w-full"/>
                        <Skeleton class="h-14 w-full"/>
                    </div>
                }>
                    {move || Suspend::new(async move {
                        let current_user_id = user_ctx.await
                            .ok()
                            .map(|u| u.user_id.clone())
                            .unwrap_or_default();
                        match members.await {
                            Ok(m) if m.is_empty() => {
                                view! {
                                    <EmptyState
                                        title="No members found"
                                        description="Team members will appear here"
                                    />
                                }.into_any()
                            },
                            Ok(m) => {
                                view! {
                                    <div class="space-y-3">
                                        {m.into_iter().map(|member| {
                                            let uid = current_user_id.clone();
                                            let role_action = update_role_action;
                                            view! {
                                                <MemberRow
                                                    member=member
                                                    current_user_id=uid
                                                    on_remove=request_remove_member
                                                    update_role_action=role_action
                                                />
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            },
                            Err(e) => {
                                let msg = e.to_string();
                                view! {
                                    <p class="text-error-foreground text-sm">{msg}</p>
                                }.into_any()
                            },
                        }
                    })}
                </Transition>
            </div>

            // Invite Member Modal
            <Modal
                show=Signal::from(show_invite_modal)
                on_close=on_close_modal
                title="Invite Team Member"
                size=ModalSize::Md
                content_min_height="200px"
                footer=modal_footer.clone()
            >
                <Show
                    when=move || invite_result.get().is_some()
                    fallback=move || view! {
                        <div class="space-y-4">
                            <div>
                                <label class="block text-sm font-medium text-foreground mb-1">
                                    "Email Address"
                                </label>
                                <input
                                    type="email"
                                    class=INPUT_CLASS
                                    placeholder="colleague@example.com"
                                    prop:value=invite_email
                                    on:input=move |ev| set_invite_email.set(event_target_value(&ev))
                                />
                            </div>
                            <div>
                                <label class="block text-sm font-medium text-foreground mb-1">
                                    "Role"
                                </label>
                                // KYO-793: correct one-time seed, not a stale-render bug.
                                // This is inside `Modal`'s `ChildrenFn`, which lives in a
                                // `<Show>` and is unmounted/re-invoked fresh on every open
                                // (see modal.rs); `invite_role` is reset to "user" before
                                // each close, so this snapshot is retaken on every reopen.
                                <crate::components::StaticSelect
                                    value=invite_role.get_untracked()
                                    options=vec![
                                        ("user", "User - Full feature access"),
                                        ("admin", "Admin - Can manage workspace settings"),
                                    ]
                                    on_change=move |val| set_invite_role.set(val)
                                />
                            </div>

                            {move || {
                                invite_error.get().map(|msg| {
                                    view! {
                                        <Alert variant=AlertVariant::Error>
                                            <AlertDescription>{msg}</AlertDescription>
                                        </Alert>
                                    }
                                })
                            }}
                        </div>
                    }
                >
                    {move || {
                        invite_result.get().map(|result| {
                            view! { <InviteMemberResultView result=result/> }
                        })
                    }}
                </Show>
            </Modal>

            // Confirm Dialog — pass the signals through so `ConfirmDialog`
            // re-reads them reactively when it opens (KYO-726). The
            // request_* helpers above set these signals right before
            // flipping `dialog_open`, so `.get_untracked()` here would
            // freeze the title/message/confirm text at the empty values
            // they held at initial render, before any dialog request fired.
            <ConfirmDialog
                open=Signal::from(dialog_open)
                title=dialog_title
                message=dialog_message
                confirm_text=dialog_confirm_text
                on_confirm=on_confirm
                on_cancel=on_cancel
            />

            // Transfer Ownership Modal
            <TransferOwnershipModal
                show_modal=show_transfer_modal
                transfer_step=transfer_step
                transfer_selected_user_id=transfer_selected_user_id
                transfer_confirmation=transfer_confirmation
                transfer_error=transfer_error
                workspace_name=transfer_workspace_name
                eligible_members=transfer_eligible_members
                selected_member=transfer_selected_member
                initiate_transfer_action=initiate_transfer_action
            />
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Pending action enum for confirm dialog
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
enum PendingAction {
    CancelInvitation(String),
    RemoveMember(String),
    CancelTransfer(String),
}

// ─────────────────────────────────────────────────────────────────────────────
// Invitation Result View
// ─────────────────────────────────────────────────────────────────────────────

/// Outcome of an invitation once it is saved: either the mail server accepted
/// the email, or the inviter gets the link to pass on themselves.
#[component]
fn InviteMemberResultView(result: InviteMemberResult) -> impl IntoView {
    let email = result.email;
    let invitation_url = result.invitation_url;
    let outcome = result.email_outcome;
    let (title, description) = invite_email_notice(outcome, &email);

    match outcome {
        InvitationEmailOutcome::Sent => view! {
            <Alert variant=AlertVariant::Success>
                <AlertTitle>{title}</AlertTitle>
                <AlertDescription>{description}</AlertDescription>
            </Alert>
        }.into_any(),
        InvitationEmailOutcome::NotConfigured
        | InvitationEmailOutcome::Failed
        | InvitationEmailOutcome::CouldNotSend
        | InvitationEmailOutcome::TimedOut => view! {
            <div class="space-y-4">
                <Alert variant=AlertVariant::Warning>
                    <AlertTitle>{title}</AlertTitle>
                    <AlertDescription>{description}</AlertDescription>
                </Alert>
                <InvitationLinkField url=invitation_url/>
            </div>
        }.into_any(),
    }
}

/// The exact title and description shown for an invitation email outcome.
fn invite_email_notice(
    outcome: InvitationEmailOutcome,
    email: &str,
) -> (&'static str, String) {
    match outcome {
        InvitationEmailOutcome::Sent => (
            "Invitation email sent",
            format!("We sent the invitation email to {email}."),
        ),
        InvitationEmailOutcome::NotConfigured => (
            "Invitation created, but no email was sent",
            format!(
                "Email is not set up on this server. Copy the link below and send it to {email}."
            ),
        ),
        InvitationEmailOutcome::Failed => (
            "Invitation created, but no email was sent",
            format!(
                "The mail server did not accept the message. Copy the link below and send it to {email}."
            ),
        ),
        InvitationEmailOutcome::CouldNotSend => (
            "Invitation created, but no email was sent",
            format!(
                "The invitation email could not be sent. Copy the link below and send it to {email}."
            ),
        ),
        InvitationEmailOutcome::TimedOut => (
            "Invitation created, but we could not confirm the email",
            format!(
                "The mail server did not answer in time, so the email may not arrive. Copy the link below and send it to {email}."
            ),
        ),
    }
}

#[component]
fn InvitationLinkField(url: String) -> impl IntoView {
    let url_for_copy = url.clone();
    view! {
        <div class="space-y-1.5">
            <label class="block text-sm font-medium text-foreground">
                "Invitation link"
            </label>
            <div class="flex items-center gap-2 rounded-md border border-border bg-muted px-3 py-2">
                <code class="flex-1 min-w-0 text-xs font-mono text-foreground break-all">
                    {url}
                </code>
                <div class="flex-shrink-0">
                    <CopyButton
                        text=Signal::stored(url_for_copy)
                        aria_label="Copy invitation link"
                    />
                </div>
            </div>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Invitation Row
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn InvitationRow(
    invitation: TeamInvitation,
    on_cancel: impl Fn(String) + Clone + 'static,
) -> impl IntoView {
    let inv_id = invitation.invitation_id.clone();
    let invitation_url = invitation.invitation_url.clone();
    // `is_admin_role` is server-computed by comparing the raw role token
    // against the admin role constant (KYO-189 P3) — a typed bool on the
    // DTO, not a string the client parses or compares. The badge below
    // renders its own lowercase "admin"/"user" text (unchanged from before
    // this refactor), not `role_display`.
    let is_admin_role = invitation.is_admin_role;
    let badge_variant = if is_admin_role {
        BadgeVariant::Secondary
    } else {
        BadgeVariant::Default
    };
    let role_label = if is_admin_role { "admin" } else { "user" };

    // Format dates
    let created = format_date(&invitation.created_at);
    let expires = format_date(&invitation.expires_at);

    view! {
        <div class="border border-border rounded-lg p-3 sm:p-4 bg-background hover:bg-muted/50 transition-colors">
            <div class="flex flex-col sm:flex-row sm:items-center gap-3 sm:gap-4">
                // Invitation info
                <div class="flex-1 min-w-0">
                    <div class="flex flex-wrap items-center gap-2 mb-1">
                        <span class="text-sm font-medium text-foreground truncate">
                            {invitation.email}
                        </span>
                        <Badge variant=badge_variant class="flex-shrink-0">
                            {role_label}
                        </Badge>
                    </div>
                    <div class="text-xs text-muted-foreground">
                        "Invited " {created}
                        <span class="mx-1">" \u{2022} "</span>
                        "Expires " {expires}
                    </div>
                </div>

                // Copy link + cancel
                <div class="flex items-center gap-1 pt-2 sm:pt-0 border-t sm:border-t-0 border-border flex-shrink-0">
                    <CopyButton
                        text=Signal::stored(invitation_url)
                        aria_label="Copy invitation link"
                    />
                    <Button
                        variant=ButtonVariant::Ghost
                        size=ButtonSize::Sm
                        on:click=move |_| on_cancel(inv_id.clone())
                        attr:title="Cancel invitation"
                    >
                        <span class="inline-flex">
                            <phosphor_leptos::Icon icon=phosphor_leptos::TRASH size="16px"/>
                        </span>
                    </Button>
                </div>
            </div>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Transfer Row
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn TransferRow(
    transfer: OwnershipTransferData,
    on_cancel: impl Fn(String) + Clone + 'static,
) -> impl IntoView {
    let transfer_id = transfer.transfer_id.clone();
    let created = format_date(&transfer.created_at);
    let expires = format_date(&transfer.expires_at);

    if transfer.is_recipient {
        // Recipient view — prominent call to action
        view! {
            <div class="border rounded-lg p-4 border-primary bg-primary/5">
                <div class="space-y-4">
                    <div class="flex items-start gap-3">
                        <span class="inline-flex mt-1 text-primary flex-shrink-0">
                            <phosphor_leptos::Icon icon=phosphor_leptos::ARROWS_LEFT_RIGHT size="20px"/>
                        </span>
                        <div class="flex-1">
                            <h4 class="font-semibold text-foreground mb-1">
                                "You've been offered workspace ownership"
                            </h4>
                            <p class="text-sm text-muted-foreground mb-2">
                                {transfer.from_user_email.clone()}
                                " wants to transfer ownership of this workspace to you."
                            </p>
                            <div class="flex items-center gap-4 text-xs text-muted-foreground">
                                <span>"Requested: " {created}</span>
                                <span>"Expires: " {expires}</span>
                            </div>
                        </div>
                    </div>
                    <div class="flex gap-2">
                        <a
                            href=format!("/accept-ownership/{transfer_id}")
                            class="inline-flex items-center justify-center gap-1.5 whitespace-nowrap rounded-md text-sm font-semibold px-4 py-2 bg-primary text-primary-foreground shadow hover:bg-primary/90 transition-colors"
                        >
                            "Review & Accept"
                        </a>
                    </div>
                </div>
            </div>
        }
        .into_any()
    } else if transfer.is_initiator {
        // Initiator view — simple row
        view! {
            <div class="border rounded-lg p-4 border-border bg-background">
                <div class="flex items-center justify-between">
                    <div class="flex-1">
                        <div class="text-sm font-medium text-foreground">
                            "Pending transfer to " {transfer.to_user_email.clone()}
                        </div>
                        <div class="flex items-center gap-4 text-xs text-muted-foreground mt-1">
                            <span>"Requested: " {created}</span>
                            <span>"Expires: " {expires}</span>
                        </div>
                    </div>
                    <Button
                        variant=ButtonVariant::Ghost
                        size=ButtonSize::Sm
                        on:click=move |_| on_cancel(transfer_id.clone())
                        attr:title="Cancel transfer"
                    >
                        <span class="inline-flex">
                            <phosphor_leptos::Icon icon=phosphor_leptos::TRASH size="16px"/>
                        </span>
                    </Button>
                </div>
            </div>
        }
        .into_any()
    } else {
        view! { <span></span> }.into_any()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Member Row
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn MemberRow(
    member: TeamMember,
    current_user_id: String,
    on_remove: impl Fn(String) + Clone + 'static,
    update_role_action: Action<(String, String), Result<(), ServerFnError>>,
) -> impl IntoView {
    let member_id_for_remove = member.user_id.clone();
    let member_id_for_role = member.user_id.clone();
    let is_self = member.user_id == current_user_id;
    let display_name = member
        .name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| member.email.clone());
    let initial = member
        .email
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    let joined = format_date(&member.joined_at);

    // Map DB role to the StaticSelect's internal value key. `is_admin_role`
    // is server-computed by comparing the raw role token against the admin
    // role constant (KYO-189 P3) — a typed bool, not a string the client
    // parses or compares against the raw token or its display label.
    let display_role = if member.is_admin_role {
        "admin"
    } else {
        "user"
    };

    view! {
        <div class="border border-border rounded-lg p-3 sm:p-4 bg-background hover:bg-muted/50 transition-colors">
            <div class="flex flex-col sm:flex-row sm:items-center gap-3 sm:gap-4">
                // Member info
                <div class="flex items-center gap-3 flex-1 min-w-0">
                    <div class="h-8 w-8 rounded-full bg-primary/10 flex items-center justify-center text-primary font-medium flex-shrink-0">
                        {initial}
                    </div>
                    <div class="min-w-0 flex-1">
                        <div class="flex flex-wrap items-center gap-2">
                            <span class="text-sm font-medium text-foreground truncate">
                                {display_name}
                            </span>
                            {member.is_owner.then(|| view! {
                                <Badge variant=BadgeVariant::Default class="text-xs flex-shrink-0">
                                    "Owner"
                                </Badge>
                            })}
                        </div>
                        <div class="text-xs sm:text-sm text-muted-foreground truncate">
                            {member.email.clone()}
                        </div>
                    </div>
                </div>

                // Controls for non-owners
                {if !member.is_owner {
                    view! {
                        <div class="flex items-center gap-2 sm:gap-3 pt-2 sm:pt-0 border-t sm:border-t-0 border-border flex-shrink-0">
                            // Role select
                            <div class="w-[100px] sm:w-[120px]">
                                <crate::components::StaticSelect
                                    value=display_role.to_string()
                                    options=vec![("user", "User"), ("admin", "Admin")]
                                    on_change=move |val| {
                                        let uid = member_id_for_role.clone();
                                        update_role_action.dispatch((uid, val));
                                    }
                                />
                            </div>

                            // Joined date (desktop only)
                            <span class="hidden sm:inline text-xs text-muted-foreground whitespace-nowrap">
                                "Joined " {joined.clone()}
                            </span>

                            // Remove button (not for self)
                            {if !is_self {
                                let remove = on_remove.clone();
                                let mid = member_id_for_remove.clone();
                                view! {
                                    <Button
                                        variant=ButtonVariant::Ghost
                                        size=ButtonSize::Sm
                                        on:click=move |_| remove(mid.clone())
                                        attr:title="Remove member"
                                    >
                                        <span class="inline-flex">
                                            <phosphor_leptos::Icon icon=phosphor_leptos::TRASH size="16px"/>
                                        </span>
                                    </Button>
                                }.into_any()
                            } else {
                                view! { <span></span> }.into_any()
                            }}
                        </div>
                    }.into_any()
                } else {
                    // Owner — just show joined date
                    view! {
                        <span class="hidden sm:inline text-xs text-muted-foreground whitespace-nowrap flex-shrink-0">
                            "Joined " {joined.clone()}
                        </span>
                    }.into_any()
                }}
            </div>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Format an RFC 3339 date string to DD/MM/YYYY.
///
/// Matches React's `new Date(...).toLocaleDateString()` output for
/// the locale used in production / Playwright tests (DD/MM/YYYY).
/// Falls back to the raw string if parsing fails.
fn format_date(rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|dt| dt.format("%d/%m/%Y").to_string())
        .unwrap_or_else(|_| rfc3339.to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// Transfer Ownership Modal
// ─────────────────────────────────────────────────────────────────────────────

/// Two-step Transfer Ownership modal.
///
/// Matches `apps/frontend/src/components/settings/TransferOwnershipModal.jsx` exactly.
/// Step 1: warning + member select + info box.
/// Step 2: error alert + transfer summary + workspace name confirmation input.
///
/// Accepts pre-derived `Memo` signals to avoid passing `Resource` through props
/// (Leptos `Resource` generic params include the codec which causes type mismatches).
#[component]
fn TransferOwnershipModal(
    show_modal: RwSignal<bool>,
    transfer_step: RwSignal<u8>,
    transfer_selected_user_id: RwSignal<String>,
    transfer_confirmation: RwSignal<String>,
    transfer_error: RwSignal<Option<String>>,
    /// Reactive workspace name derived from user context in the parent.
    workspace_name: Memo<String>,
    /// Reactive list of eligible members (non-owners, not self) from the parent.
    eligible_members: Memo<Vec<TeamMember>>,
    /// Reactive currently selected member (derived from members + selected_user_id).
    selected_member: Memo<Option<TeamMember>>,
    initiate_transfer_action: Action<String, Result<(), ServerFnError>>,
) -> impl IntoView {
    let on_close_transfer = Callback::new(move |()| {
        show_modal.set(false);
        transfer_step.set(1);
        transfer_selected_user_id.set(String::new());
        transfer_confirmation.set(String::new());
        transfer_error.set(None);
    });

    // Footer — re-callable Arc<dyn Fn> (required by Modal's ChildrenFn)
    let transfer_modal_footer: Arc<dyn Fn() -> AnyView + Send + Sync> =
        Arc::new(move || {
            let step = transfer_step.get();

            if step == 1 {
                let no_selection = transfer_selected_user_id.get().is_empty();
                view! {
                    <Button
                        variant=ButtonVariant::Outline
                        on:click=move |_| {
                            show_modal.set(false);
                        }
                    >
                        "Cancel"
                    </Button>
                    <Button
                        variant=ButtonVariant::Default
                        disabled=no_selection
                        on:click=move |_| {
                            if !transfer_selected_user_id.get_untracked().is_empty() {
                                transfer_step.set(2);
                            }
                        }
                    >
                        "Next"
                    </Button>
                }.into_any()
            } else {
                let transfer_disabled = Signal::derive(move || {
                    initiate_transfer_action.pending().get()
                        || transfer_confirmation.get() != workspace_name.get()
                });
                let is_submitting = Signal::derive(move || initiate_transfer_action.pending().get());
                view! {
                    <Button
                        variant=ButtonVariant::Outline
                        on:click=move |_| {
                            transfer_step.set(1);
                            transfer_confirmation.set(String::new());
                        }
                    >
                        "Back"
                    </Button>
                    <Button
                        variant=ButtonVariant::Destructive
                        disabled=transfer_disabled
                        on:click=move |_| {
                            let uid = transfer_selected_user_id.get_untracked();
                            if !uid.is_empty() {
                                initiate_transfer_action.dispatch(uid);
                            }
                        }
                    >
                        {move || if is_submitting.get() { "Transferring..." } else { "Transfer Ownership" }}
                    </Button>
                }.into_any()
            }
        });

    view! {
        <Modal
            show=Signal::from(show_modal)
            on_close=on_close_transfer
            title="Transfer Workspace Ownership"
            size=ModalSize::Md
            footer=transfer_modal_footer
        >
            // Step 1: Select member
            <Show when=move || transfer_step.get() == 1>
                <div class="space-y-4">
                    <Alert variant=AlertVariant::Warning>
                        <AlertDescription>
                            <strong>"Warning:"</strong>
                            " Transferring ownership will remove your owner privileges. "
                            "You will no longer be able to manage billing, delete the workspace, or transfer ownership again."
                        </AlertDescription>
                    </Alert>

                    <div>
                        <label class="block text-sm font-medium text-foreground mb-2">
                            "Select New Owner"
                        </label>
                        {move || {
                            let eligible = eligible_members.get();
                            if eligible.is_empty() {
                                view! {
                                    <p class="text-sm text-muted-foreground mt-2">
                                        "No eligible members. Invite members first."
                                    </p>
                                }.into_any()
                            } else {
                                view! {
                                    <Select
                                        value=Signal::derive(move || transfer_selected_user_id.get())
                                        options=Signal::derive(move || {
                                            eligible_members.get().into_iter().map(|m| {
                                                let val = m.user_id.clone();
                                                let label = m.name
                                                    .filter(|n: &String| !n.is_empty())
                                                    .map(|n| format!("{} ({})", n, m.email))
                                                    .unwrap_or_else(|| m.email.clone());
                                                (val, label)
                                            }).collect()
                                        })
                                        on_change=move |val| transfer_selected_user_id.set(val)
                                        placeholder="Choose a workspace member..."
                                    />
                                }.into_any()
                            }
                        }}
                    </div>

                    <div class="bg-muted p-4 rounded-md space-y-2">
                        <h4 class="font-medium text-sm text-foreground">
                            "What happens when you transfer ownership?"
                        </h4>
                        <ul class="text-sm text-muted-foreground space-y-1 list-disc list-inside">
                            <li>"The new owner will have full control of the workspace"</li>
                            <li>"They can manage billing, delete the workspace, and remove members"</li>
                            <li>"You will remain as a workspace admin (unless the new owner changes your role)"</li>
                            <li>"The transfer request expires in 7 days if not accepted"</li>
                        </ul>
                    </div>
                </div>
            </Show>

            // Step 2: Final confirmation
            <Show when=move || transfer_step.get() == 2>
                <div class="space-y-4">
                    <Alert variant=AlertVariant::Error>
                        <AlertDescription>
                            <strong>"Final Confirmation Required"</strong>
                            <p class="mt-1">"This action cannot be undone once the recipient accepts."</p>
                        </AlertDescription>
                    </Alert>

                    <div class="bg-muted p-4 rounded-md space-y-2">
                        <div class="text-sm">
                            <span class="text-muted-foreground">"Transfer ownership to:"</span>
                            <div class="mt-1 font-medium text-foreground">
                                {move || selected_member.get()
                                    .as_ref()
                                    .and_then(|m| m.name.clone())
                                    .filter(|n: &String| !n.is_empty())
                                    .or_else(|| selected_member.get().as_ref().map(|m| m.email.clone()))
                                    .unwrap_or_default()}
                            </div>
                            <div class="text-xs text-muted-foreground">
                                {move || selected_member.get().as_ref().map(|m| m.email.clone()).unwrap_or_default()}
                            </div>
                        </div>
                    </div>

                    <div>
                        <label class="block text-sm font-medium text-foreground mb-2">
                            "Type the workspace name to confirm: "
                            <span class="font-mono text-primary">{move || workspace_name.get()}</span>
                        </label>
                        <input
                            type="text"
                            class=INPUT_CLASS
                            placeholder="Enter workspace name"
                            prop:value=transfer_confirmation
                            on:input=move |ev| transfer_confirmation.set(event_target_value(&ev))
                        />
                    </div>

                    {move || {
                        let conf = transfer_confirmation.get();
                        let ws_name = workspace_name.get();
                        if !conf.is_empty() && conf != ws_name {
                            view! {
                                <p class="text-sm text-error-foreground">
                                    "Workspace name does not match"
                                </p>
                            }.into_any()
                        } else {
                            view! { <span></span> }.into_any()
                        }
                    }}

                    {move || {
                        transfer_error.get().map(|e| view! {
                            <Alert variant=AlertVariant::Error>
                                <AlertDescription>{e}</AlertDescription>
                            </Alert>
                        })
                    }}
                </div>
            </Show>
        </Modal>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tracing::Level;

    use kyomi_test_tracing::capture_tracing;

    use super::*;

    /// Minimal `UserContext` fixture — only `user_id` varies between the
    /// cases below.
    fn user_ctx_fixture(user_id: &str) -> UserContext {
        UserContext {
            user_id: user_id.to_string(),
            email: "user@example.com".to_string(),
            name: None,
            workspace_id: Some("ws-1".to_string()),
            workspace_name: Some("Test Workspace".to_string()),
            is_owner: false,
            subscription_status: "active".to_string(),
            is_personal_mode: false,
            is_self_hosted: false,
            billing_enabled: false,
            billing_lapsed: false,
            local_agents_available: false,
            capabilities: HashMap::new(),
            chart_palette: "balanced".to_string(),
            permissions: Vec::new(),
        }
    }

    /// Minimal `TeamMember` fixture — only `user_id` and `is_owner` vary
    /// between the cases below.
    fn member_fixture(user_id: &str, is_owner: bool) -> TeamMember {
        TeamMember {
            user_id: user_id.to_string(),
            email: format!("{user_id}@example.com"),
            name: None,
            role: if is_owner { "workspace_admin".to_string() } else { "workspace_user".to_string() },
            role_display: if is_owner { "Admin".to_string() } else { "Member".to_string() },
            is_admin_role: is_owner,
            is_owner,
            joined_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    // ── current_user_id_from ───────────────────────────────────────────────

    #[test]
    fn current_user_id_from_failed_fetch_yields_empty_string_and_logs() {
        let logs = capture_tracing();

        let id = current_user_id_from(Some(Err(ServerFnError::new("simulated network failure"))));

        assert_eq!(id, "", "a failed fetch must fail closed to an empty user id, unchanged from before KYO-240");

        let warnings = logs.events_at(Level::WARN);
        assert_eq!(
            warnings.len(),
            1,
            "expected exactly one WARN-level diagnostic for the failed fetch; captured: {:?}",
            logs.events()
        );
        assert!(warnings[0].1.contains("simulated network failure"));
    }

    #[test]
    fn current_user_id_from_loading_yields_empty_string_without_logging() {
        let logs = capture_tracing();

        let id = current_user_id_from(None);

        assert_eq!(id, "");
        assert!(logs.events().is_empty());
    }

    #[test]
    fn current_user_id_from_success_returns_the_fetched_id_without_logging() {
        let logs = capture_tracing();

        let id = current_user_id_from(Some(Ok(user_ctx_fixture("user-42"))));

        assert_eq!(id, "user-42");
        assert!(logs.events().is_empty());
    }

    // ── is_owner_from ───────────────────────────────────────────────────────

    #[test]
    fn is_owner_from_failed_fetch_yields_false_and_logs() {
        let logs = capture_tracing();

        // Even a `current_user_id` that would match, had the fetch
        // succeeded, must not make the caller think it's the owner.
        let is_owner = is_owner_from(Some(Err(ServerFnError::new("simulated timeout"))), "user-1");

        assert!(!is_owner, "a failed members fetch must fail closed to false, unchanged from before KYO-240");

        let warnings = logs.events_at(Level::WARN);
        assert_eq!(
            warnings.len(),
            1,
            "expected exactly one WARN-level diagnostic for the failed fetch; captured: {:?}",
            logs.events()
        );
        assert!(warnings[0].1.contains("simulated timeout"));
    }

    #[test]
    fn is_owner_from_loading_yields_false_without_logging() {
        let logs = capture_tracing();

        let is_owner = is_owner_from(None, "user-1");

        assert!(!is_owner);
        assert!(logs.events().is_empty());
    }

    #[test]
    fn is_owner_from_success_matches_the_current_user_as_owner() {
        let members = vec![member_fixture("user-1", true), member_fixture("user-2", false)];
        assert!(is_owner_from(Some(Ok(members)), "user-1"));
    }

    #[test]
    fn is_owner_from_success_does_not_match_a_non_owner_member() {
        let members = vec![member_fixture("user-1", false), member_fixture("user-2", true)];
        assert!(!is_owner_from(Some(Ok(members)), "user-1"));
    }

    #[test]
    fn is_owner_from_never_matches_the_empty_string_fallback_id() {
        // Regression guard for the specific degrade-to-`""` behaviour KYO-240
        // was told to preserve exactly: if a member row somehow had an empty
        // `user_id` (it never legitimately would), a failed UserContext
        // fetch must still not spuriously grant ownership.
        let members = vec![member_fixture("", true)];
        assert!(!is_owner_from(Some(Ok(members)), ""));
    }

    // ── current_user_id memoization (KYO-240 review fix) ────────────────────
    //
    // `TeamPageInner` hoists `current_user_id_from` into a `Memo` so its
    // `tracing::warn!` only fires when `user_ctx` itself changes — never
    // merely because a reactive scope that also happens to read `user_ctx`
    // reran for an unrelated reason (a `members`/`transfers` refetch). This
    // reproduces that shape directly against `leptos::prelude::Memo`
    // (standing a plain `signal` in for the co-read resource) rather than
    // against the real `LocalResource`/`Suspend` machinery, which isn't
    // exercisable outside a running component tree.
    #[test]
    fn current_user_id_from_memoized_does_not_relog_when_an_unrelated_signal_changes() {
        let owner = Owner::new();
        owner.set();

        let (user_ctx, _set_user_ctx) =
            signal(Some(Err::<UserContext, ServerFnError>(ServerFnError::new("simulated network failure"))));
        // Stands in for `members`/`transfers`: a co-read resource whose own
        // refetch reruns the surrounding scope without `user_ctx` changing.
        let (unrelated, set_unrelated) = signal(0u32);

        let current_user_id = Memo::new(move |_| current_user_id_from(user_ctx.get()));

        let logs = capture_tracing();

        // First evaluation, mirroring the button-visibility closure reading
        // both signals together.
        assert_eq!(current_user_id.get(), "");
        let _ = unrelated.get();

        // Simulate an unrelated resource refetch (e.g. `members_version` or
        // `transfers_version` bumping): `user_ctx`'s own signal is
        // untouched, so the memo must not recompute — and must not re-log.
        set_unrelated.set(1);
        assert_eq!(current_user_id.get(), "");
        let _ = unrelated.get();

        let warnings = logs.events_at(Level::WARN);
        assert_eq!(
            warnings.len(),
            1,
            "the UserContext-fetch-failure warning must log exactly once across two \
             evaluations where only the unrelated co-read signal changed, not once per \
             evaluation; captured: {:?}",
            logs.events()
        );
    }

    // ── invite_email_notice ─────────────────────────────────────────────────

    #[test]
    fn invite_notice_says_sent_only_after_acceptance() {
        assert_eq!(
            invite_email_notice(InvitationEmailOutcome::Sent, "coworker@test.local"),
            (
                "Invitation email sent",
                "We sent the invitation email to coworker@test.local.".to_string(),
            )
        );
    }

    #[test]
    fn invite_notice_says_plainly_when_email_is_not_set_up() {
        assert_eq!(
            invite_email_notice(InvitationEmailOutcome::NotConfigured, "coworker@test.local"),
            (
                "Invitation created, but no email was sent",
                "Email is not set up on this server. Copy the link below and send it to coworker@test.local.".to_string(),
            )
        );
    }

    #[test]
    fn invite_notice_says_plainly_when_the_mail_server_refuses() {
        assert_eq!(
            invite_email_notice(InvitationEmailOutcome::Failed, "coworker@test.local"),
            (
                "Invitation created, but no email was sent",
                "The mail server did not accept the message. Copy the link below and send it to coworker@test.local.".to_string(),
            )
        );
    }

    #[test]
    fn invite_notice_does_not_blame_the_mail_server_for_a_local_send_error() {
        assert_eq!(
            invite_email_notice(InvitationEmailOutcome::CouldNotSend, "coworker@test.local"),
            (
                "Invitation created, but no email was sent",
                "The invitation email could not be sent. Copy the link below and send it to coworker@test.local.".to_string(),
            )
        );
    }

    #[test]
    fn invite_notice_says_plainly_when_the_mail_server_does_not_answer() {
        assert_eq!(
            invite_email_notice(InvitationEmailOutcome::TimedOut, "coworker@test.local"),
            (
                "Invitation created, but we could not confirm the email",
                "The mail server did not answer in time, so the email may not arrive. Copy the link below and send it to coworker@test.local.".to_string(),
            )
        );
    }
}
