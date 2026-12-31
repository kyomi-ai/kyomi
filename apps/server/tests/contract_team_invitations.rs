// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1077: invitation email outcomes and invitation links.
//!
//! The invitation is saved whatever the mail server does; the server reports
//! only what really happened, and only admins/owners can see invitation links.

use std::collections::HashMap;
use std::time::Duration;

use kyomi_auth::email_service::EmailService;
use kyomi_auth::test_mail::MailServer;
use kyomi_test_harness::{
    cleanup_test_user, server_fn_url, setup_auth_context_with_email_service, AuthContext,
};
use kyomi_ui::server_fns::profile::{AcceptInvitation, GetInvitationForAccept};
use kyomi_ui::types::InviteMemberResult;
use leptos::server_fn::ServerFn;
use serde_json::json;

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
}

fn self_hosted(config: &mut kyomi_core::Config) {
    config.self_hosted = true;
    config.mode = kyomi_core::config::KyomiMode::SelfHosted;
    config.frontend_url = "https://selfhosted.kyomi.test".into();
    config.webauthn_rp_id = "selfhosted.kyomi.test".into();
}

fn cloud(config: &mut kyomi_core::Config) {
    config.self_hosted = false;
    config.mode = kyomi_core::config::KyomiMode::Saas;
    config.frontend_url = "https://cloud.kyomi.test".into();
    config.webauthn_rp_id = "cloud.kyomi.test".into();
}

async fn post_form<T: ServerFn>(
    ctx: &AuthContext,
    body: String,
) -> reqwest::Response {
    client()
        .post(server_fn_url::<T>(&ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .body(body)
        .send()
        .await
        .expect("server function request")
}

async fn invite(ctx: &AuthContext, email: &str) -> reqwest::Response {
    let body = serde_urlencoded::to_string([("email", email), ("role", "user")])
        .expect("encode invite");
    post_form::<kyomi_ui::server_fns::team::InviteMember>(ctx, body).await
}

async fn list_invitations(ctx: &AuthContext) -> reqwest::Response {
    post_form::<kyomi_ui::server_fns::team::ListWorkspaceInvitations>(ctx, String::new()).await
}

async fn invite_result(response: reqwest::Response) -> InviteMemberResult {
    let status = response.status();
    let body = response.text().await.expect("body");
    assert!(status.is_success(), "invite failed: {status}: {body}");
    serde_json::from_str::<InviteMemberResult>(&body)
        .unwrap_or_else(|e| panic!("invite response was not an InviteMemberResult: {e}: {body}"))
}

async fn invitation_row(ctx: &AuthContext, invitation_id: &str) -> (String, String) {
    let status: String = kyomi_core::db_fetch_scalar!(
        &ctx.db,
        String,
        "SELECT status FROM workspace_invitations WHERE invitation_id = $1",
        invitation_id
    )
    .expect("invitation status");
    let email: String = kyomi_core::db_fetch_scalar!(
        &ctx.db,
        String,
        "SELECT email FROM workspace_invitations WHERE invitation_id = $1",
        invitation_id
    )
    .expect("invitation email");
    (status, email)
}

fn invitation_id_from_url(url: &str) -> &str {
    url.rsplit('/')
        .next()
        .filter(|id| id.starts_with("inv-"))
        .unwrap_or_else(|| panic!("not an invitation URL: {url}"))
}

async fn seed_member(ctx: &AuthContext, email: &str) -> AuthContext {
    let user = kyomi_auth::user_service::create_user(&ctx.db, email, Some("Member"), true)
        .await
        .expect("create member");
    kyomi_auth::workspace_service::create_workspace_user(
        &ctx.db,
        &ctx.workspace_id,
        &user.user_id,
        "workspace_user",
    )
    .await
    .expect("add member");
    let claims = HashMap::from([
        ("workspace_id".to_string(), json!(ctx.workspace_id)),
        ("email".to_string(), json!(email)),
    ]);
    let access_token =
        kyomi_auth::jwt::create_access_token_str(&user.user_id, &ctx.jwt_secret, 60, claims)
            .expect("member token");
    AuthContext {
        base_url: ctx.base_url.clone(),
        access_token,
        user_id: user.user_id,
        workspace_id: ctx.workspace_id.clone(),
        db: ctx.db.clone(),
        kv: ctx.kv.clone(),
        encryption_key: ctx.encryption_key.clone(),
        jwt_secret: ctx.jwt_secret.clone(),
        ws_manager: ctx.ws_manager.clone(),
    }
}

async fn seed_other_user(ctx: &AuthContext, email: &str) -> AuthContext {
    let user = kyomi_auth::user_service::create_user(&ctx.db, email, Some("Other"), true)
        .await
        .expect("create other user");
    let workspace_id = kyomi_auth::user_service::create_workspace_for_user(
        &ctx.db,
        &user.user_id,
        Some("Other"),
        email,
        None,
    )
    .await
    .expect("create other workspace");
    let claims = HashMap::from([
        ("workspace_id".to_string(), json!(workspace_id)),
        ("email".to_string(), json!(email)),
    ]);
    let access_token =
        kyomi_auth::jwt::create_access_token_str(&user.user_id, &ctx.jwt_secret, 60, claims)
            .expect("other token");
    AuthContext {
        base_url: ctx.base_url.clone(),
        access_token,
        user_id: user.user_id,
        workspace_id,
        db: ctx.db.clone(),
        kv: ctx.kv.clone(),
        encryption_key: ctx.encryption_key.clone(),
        jwt_secret: ctx.jwt_secret.clone(),
        ws_manager: ctx.ws_manager.clone(),
    }
}

async fn cleanup(ctx: &AuthContext, emails: &[&str]) {
    let _ = kyomi_core::db_execute!(
        &ctx.db,
        "DELETE FROM workspace_invitations WHERE workspace_id = $1",
        &ctx.workspace_id
    );
    for email in emails {
        cleanup_test_user(&ctx.db, email).await;
    }
}

async fn sent_invitation_saves_and_reports_exact_link(
    config: &dyn Fn(&mut kyomi_core::Config),
    expected_base: &str,
    suffix: &str,
) {
    let mail = MailServer::start().await;
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        suffix,
        config,
        mail.service(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    assert_eq!(result.email, invitee);
    assert!(
        result.invitation_url.starts_with(&format!("{expected_base}/accept-invite/inv-")),
        "link must use the server's frontend URL: {}",
        result.invitation_url
    );
    assert_eq!(
        result.email_outcome,
        kyomi_ui::types::InvitationEmailOutcome::Sent
    );
    assert_eq!(
        result.invitation_url,
        format!(
            "{expected_base}/accept-invite/{}",
            invitation_id_from_url(&result.invitation_url)
        )
    );

    let invitation_id = invitation_id_from_url(&result.invitation_url);
    let (status, email) = invitation_row(&ctx, invitation_id).await;
    assert_eq!(status, "pending");
    assert_eq!(email, invitee);

    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the mail server must have accepted one message");
    assert_eq!(messages[0].recipient, invitee);
    assert!(
        messages[0].body.contains(&result.invitation_url),
        "the emailed link must be the returned link: {}",
        messages[0].body
    );

    let listing = list_invitations(&ctx).await;
    assert!(listing.status().is_success());
    let rows: Vec<kyomi_ui::types::TeamInvitation> =
        listing.json().await.expect("invitations JSON");
    let row = rows
        .iter()
        .find(|row| row.email == invitee)
        .unwrap_or_else(|| panic!("saved invitation not listed: {rows:?}"));
    assert_eq!(row.invitation_url, result.invitation_url);

    cleanup(&ctx, &[&invitee]).await;
}

#[tokio::test]
async fn self_hosted_sent_invitation_saves_and_reports_the_exact_link() {
    sent_invitation_saves_and_reports_exact_link(
        &self_hosted,
        "https://selfhosted.kyomi.test",
        &uuid::Uuid::new_v4().simple().to_string(),
    )
    .await;
}

#[tokio::test]
async fn cloud_sent_invitation_saves_and_reports_the_exact_link() {
    sent_invitation_saves_and_reports_exact_link(
        &cloud,
        "https://cloud.kyomi.test",
        &uuid::Uuid::new_v4().simple().to_string(),
    )
    .await;
}

#[tokio::test]
async fn unconfigured_email_still_saves_invitation_and_returns_its_link() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        EmailService::unconfigured_for_tests(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    assert_eq!(
        result.email_outcome,
        kyomi_ui::types::InvitationEmailOutcome::NotConfigured
    );
    assert!(
        result.invitation_url.starts_with("https://selfhosted.kyomi.test/accept-invite/inv-"),
        "{}",
        result.invitation_url
    );
    let invitation_id = invitation_id_from_url(&result.invitation_url);
    let (status, email) = invitation_row(&ctx, invitation_id).await;
    assert_eq!(status, "pending", "the invitation must be saved even without email");
    assert_eq!(email, invitee);

    let listing = list_invitations(&ctx).await;
    assert!(listing.status().is_success());
    let rows: Vec<kyomi_ui::types::TeamInvitation> =
        listing.json().await.expect("invitations JSON");
    let row = rows
        .iter()
        .find(|row| row.email == invitee)
        .expect("saved invitation must be listed");
    assert_eq!(row.invitation_url, result.invitation_url);

    cleanup(&ctx, &[&invitee]).await;
}

#[tokio::test]
async fn refused_email_still_saves_invitation_and_returns_its_link() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let mail = MailServer::start_refusing().await;
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        mail.service(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    assert_eq!(
        result.email_outcome,
        kyomi_ui::types::InvitationEmailOutcome::Failed
    );
    assert!(mail.messages().is_empty(), "the mail server refused the message");
    let invitation_id = invitation_id_from_url(&result.invitation_url);
    let (status, email) = invitation_row(&ctx, invitation_id).await;
    assert_eq!(status, "pending", "the invitation must be saved even when email fails");
    assert_eq!(email, invitee);

    let listing = list_invitations(&ctx).await;
    assert!(listing.status().is_success());
    let rows: Vec<kyomi_ui::types::TeamInvitation> =
        listing.json().await.expect("invitations JSON");
    let row = rows
        .iter()
        .find(|row| row.email == invitee)
        .expect("saved invitation must be listed");
    assert_eq!(row.invitation_url, result.invitation_url);

    cleanup(&ctx, &[&invitee]).await;
}

#[tokio::test]
async fn pending_invitation_links_are_only_served_to_team_managers() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        EmailService::unconfigured_for_tests(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");
    let member_email = format!("member-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    let member = seed_member(&ctx, &member_email).await;

    let denied = list_invitations(&member).await;
    assert!(
        !denied.status().is_success(),
        "a non-admin member must not be able to list invitations"
    );
    let body = denied.text().await.expect("denied body");
    assert!(
        body.contains("Workspace admin access required"),
        "expected the permission refusal, got: {body}"
    );
    assert!(
        !body.contains(&result.invitation_url) && !body.contains(invitation_id_from_url(&result.invitation_url)),
        "the refusal must not leak the invitation link: {body}"
    );

    cleanup(&ctx, &[&invitee, &member_email]).await;
}

#[tokio::test]
async fn another_email_address_cannot_open_or_accept_the_invitation() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        EmailService::unconfigured_for_tests(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");
    let other_email = format!("other-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    let invitation_id = invitation_id_from_url(&result.invitation_url).to_string();
    let other = seed_other_user(&ctx, &other_email).await;

    let fetch_body = serde_urlencoded::to_string([("invitation_id", invitation_id.as_str())])
        .expect("encode fetch");
    let fetched = post_form::<GetInvitationForAccept>(&other, fetch_body).await;
    assert!(fetched.status().is_success(), "fetch: {}", fetched.status());
    let body = fetched.text().await.expect("fetch body");
    assert_eq!(
        body.trim(),
        "null",
        "a non-recipient must not see the invitation: {body}"
    );
    assert!(!body.contains("Workspace"), "must not leak workspace details: {body}");

    let accept_body = serde_urlencoded::to_string([("invitation_id", invitation_id.as_str())])
        .expect("encode accept");
    let accepted = post_form::<AcceptInvitation>(&other, accept_body).await;
    assert!(
        !accepted.status().is_success(),
        "another email address must not accept the invitation"
    );
    let body = accepted.text().await.expect("accept body");
    assert!(
        body.contains("This invitation is addressed to a different account"),
        "expected the recipient mismatch refusal, got: {body}"
    );

    cleanup(&ctx, &[&invitee, &other_email]).await;
}

#[tokio::test]
async fn invited_email_can_open_and_accept_the_returned_link() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        EmailService::unconfigured_for_tests(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");

    let result = invite_result(invite(&ctx, &invitee).await).await;
    let invitation_id = invitation_id_from_url(&result.invitation_url).to_string();
    let invited_user = seed_other_user(&ctx, &invitee).await;

    let fetch_body = serde_urlencoded::to_string([("invitation_id", invitation_id.as_str())])
        .expect("encode fetch");
    let fetched = post_form::<GetInvitationForAccept>(&invited_user, fetch_body).await;
    assert!(fetched.status().is_success(), "fetch: {}", fetched.status());
    let details: serde_json::Value = fetched.json().await.expect("invitation details");
    assert_eq!(details["invitation_id"], invitation_id);
    assert_eq!(details["status"], "pending");

    let accept_body = serde_urlencoded::to_string([("invitation_id", invitation_id.as_str())])
        .expect("encode accept");
    let accepted = post_form::<AcceptInvitation>(&invited_user, accept_body).await;
    assert!(
        accepted.status().is_success(),
        "the invited email must be able to accept: {}: {}",
        accepted.status(),
        accepted.text().await.unwrap_or_default()
    );

    let (status, email) = invitation_row(&ctx, &invitation_id).await;
    assert_eq!(status, "accepted");
    assert_eq!(email, invitee);
    let membership: i64 = kyomi_core::db_fetch_scalar!(
        &ctx.db,
        i64,
        "SELECT COUNT(*) FROM workspace_users WHERE workspace_id = $1 AND user_id = $2",
        &ctx.workspace_id,
        &invited_user.user_id
    )
    .expect("membership count");
    assert_eq!(membership, 1, "accepting the link must add the coworker to the workspace");

    cleanup(&ctx, &[&invitee]).await;
}

#[tokio::test]
async fn slow_mail_server_is_awaited_before_reporting_sent() {
    // Slow but accepting: the request waits for the server's answer, then
    // reports Sent only once the server has accepted the message.
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let mail = MailServer::start_delayed(Duration::from_millis(300)).await;
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        mail.service(),
    )
    .await
    .expect("in-process server");
    let invitee = format!("invitee-{suffix}@test.local");

    let started = std::time::Instant::now();
    let result = invite_result(invite(&ctx, &invitee).await).await;
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "the invite must wait for the mail server's answer"
    );
    assert_eq!(
        result.email_outcome,
        kyomi_ui::types::InvitationEmailOutcome::Sent
    );
    assert_eq!(mail.messages().len(), 1);

    cleanup(&ctx, &[&invitee]).await;
}

#[tokio::test]
async fn non_admin_member_cannot_invite_or_see_links() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ctx = setup_auth_context_with_email_service(
        "Invite Test User",
        "invite",
        &suffix,
        &self_hosted,
        EmailService::unconfigured_for_tests(),
    )
    .await
    .expect("in-process server");
    let member_email = format!("member-{suffix}@test.local");
    let invitee = format!("invitee-{suffix}@test.local");
    let member = seed_member(&ctx, &member_email).await;

    let denied = invite(&member, &invitee).await;
    assert!(!denied.status().is_success());
    let body = denied.text().await.expect("denied invite body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    cleanup(&ctx, &[&invitee, &member_email]).await;
}
