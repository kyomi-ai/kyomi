// SPDX-License-Identifier: AGPL-3.0-or-later
//! What happens when a sign-in overlaps another sign-in or a change to its
//! connection. Nothing may be stored for a connection that changed.
use super::*;
use crate::mcp_connection_service::tests::save_during_change;
use crate::mcp_connection_service::{
    clear_own_token, delete_connection, delete_expired_sign_ins, update_connection,
};
use kyomi_types::mcp_connection::McpConnectionUpdate;

const OTHER_RESOURCE: &str = "https://resource.example.com/replacement";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Address,
    Mode,
    Kind,
    Delete,
}

async fn apply(f: &Fixture, connection: &McpConnection, change: Change) {
    let id = &connection.connection_id;
    let update = |endpoint: &str, auth_kind| McpConnectionUpdate {
        name: connection.name.clone(),
        slug: None,
        endpoint: endpoint.into(),
        auth_kind,
        credential_mode: connection.credential_mode,
        loaded: connection.settings(),
    };
    match change {
        Change::Address => {
            update_connection(
                &f.db,
                &f.admin,
                Deployment::KyomiCloud,
                id,
                update(OTHER_RESOURCE, McpAuthKind::Oauth),
            )
            .await
            .unwrap();
        }
        Change::Kind => {
            update_connection(
                &f.db,
                &f.admin,
                Deployment::KyomiCloud,
                id,
                update(RESOURCE, McpAuthKind::Bearer),
            )
            .await
            .unwrap();
        }
        Change::Mode => {
            let mode = match connection.credential_mode {
                McpCredentialMode::Shared => McpCredentialMode::Private,
                McpCredentialMode::Private => McpCredentialMode::Shared,
            };
            let mut input = update(&connection.endpoint, connection.auth_kind);
            input.credential_mode = mode;
            update_connection(&f.db, &f.admin, Deployment::KyomiCloud, id, input)
                .await
                .unwrap();
        }
        Change::Delete => delete_connection(&f.db, &f.admin, id).await.unwrap(),
    }
}

async fn a_change_before_the_callback_stores_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    for (number, (mode, change)) in [
        (McpCredentialMode::Shared, Change::Address),
        (McpCredentialMode::Shared, Change::Mode),
        (McpCredentialMode::Shared, Change::Kind),
        (McpCredentialMode::Shared, Change::Delete),
        (McpCredentialMode::Private, Change::Address),
        (McpCredentialMode::Private, Change::Mode),
    ]
    .into_iter()
    .enumerate()
    {
        let connection = oauth(&f, &format!("changed {number}"), mode).await;
        let started = start(&service, &f, &f.admin, &connection).await;
        apply(&f, &connection, change).await;
        refused(&service, &f, &f.admin, callback(&started)).await;
        assert_eq!(f.rows(&connection.connection_id).await, 0, "{change:?}");
        assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    }
    f.cleanup().await;
}
on_both_databases!(a_change_before_the_callback_stores_nothing);

/// The callback is already exchanging its code when the connection changes.
async fn a_change_during_the_exchange_stores_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    provider.hold_token.store(true, Ordering::SeqCst);
    for (number, (mode, change)) in [
        (McpCredentialMode::Shared, Change::Address),
        (McpCredentialMode::Shared, Change::Mode),
        (McpCredentialMode::Shared, Change::Kind),
        (McpCredentialMode::Shared, Change::Delete),
        (McpCredentialMode::Private, Change::Address),
        (McpCredentialMode::Private, Change::Mode),
    ]
    .into_iter()
    .enumerate()
    {
        let connection = oauth(&f, &format!("exchanging {number}"), mode).await;
        let started = start(&service, &f, &f.admin, &connection).await;
        let exchange = refused(&service, &f, &f.admin, callback(&started));
        tokio::pin!(exchange);
        tokio::select! {
            _ = &mut exchange => panic!("callback finished before the change"),
            _ = provider.entered.notified() => {}
        }
        apply(&f, &connection, change).await;
        provider.release.notify_one();
        let error = exchange.await;
        assert!(matches!(error, Error::Conflict(_)), "{change:?}: {error:?}");
        assert_eq!(f.rows(&connection.connection_id).await, 0, "{change:?}");
    }
    f.cleanup().await;
}
on_both_databases!(a_change_during_the_exchange_stores_nothing);

/// The change holds the connection's lock, uncommitted, while the callback
/// tries to store its credential.
async fn a_commit_racing_a_change_stores_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    provider.hold_token.store(true, Ordering::SeqCst);
    for (name, change) in [
        (
            "address",
            format!("UPDATE mcp_connections SET endpoint = '{OTHER_RESOURCE}' WHERE connection_id = $1"),
        ),
        (
            "mode",
            "UPDATE mcp_connections SET credential_mode = 'private' WHERE connection_id = $1"
                .to_string(),
        ),
        (
            "kind",
            "UPDATE mcp_connections SET auth_kind = 'bearer' WHERE connection_id = $1".to_string(),
        ),
    ] {
        let connection = oauth(&f, name, McpCredentialMode::Shared).await;
        let id = &connection.connection_id;
        let started = start(&service, &f, &f.admin, &connection).await;
        let mut exchange = Box::pin(service.callback(&f.db, &f.admin, callback(&started), &KEY));
        tokio::select! {
            _ = &mut exchange => panic!("callback finished before the change"),
            _ = provider.entered.notified() => {}
        }
        let release = provider.clone();
        let error = save_during_change(&f, &change, id, async move {
            release.release.notify_one();
            exchange.await.map(|_| ()).map_err(|failure| failure.error)
        })
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Conflict(_)), "{name}: {error:?}");
        assert_eq!(f.rows(id).await, 0, "{name}");
        assert_eq!(f.pending_sign_ins(id).await, 0, "{name}");
    }
    f.cleanup().await;
}
on_both_databases!(a_commit_racing_a_change_stores_nothing);

async fn a_newer_sign_in_replaces_the_one_in_flight(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    let old = start(&service, &f, &f.admin, &connection).await;
    provider.hold_token.store(true, Ordering::SeqCst);
    let mut exchange = Box::pin(refused(&service, &f, &f.admin, callback(&old)));
    tokio::select! {
        _ = &mut exchange => panic!("callback finished before the replacement"),
        _ = provider.entered.notified() => {}
    }
    let replacement = start(&service, &f, &f.admin, &connection).await;
    provider.release.notify_one();
    exchange.as_mut().await;
    drop(exchange);
    assert_eq!(f.rows(id).await, 0);
    provider.hold_token.store(false, Ordering::SeqCst);
    service
        .callback(&f.db, &f.admin, callback(&replacement), &KEY)
        .await
        .unwrap();
    assert_eq!(f.rows(id).await, 1);
    f.cleanup().await;
}
on_both_databases!(a_newer_sign_in_replaces_the_one_in_flight);

/// The connection changes while `start` is discovering: it must not record a
/// sign-in, nor disturb the one made against the new address.
async fn a_start_overtaken_by_a_change_records_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    provider.hold_discovery.store(true, Ordering::SeqCst);
    let mut starting = Box::pin(service.start(&f.db, &f.admin, id, input(), &KEY));
    tokio::select! {
        _ = &mut starting => panic!("start finished before the change"),
        _ = provider.entered.notified() => {}
    }
    apply(&f, &connection, Change::Address).await;
    db_execute!(
        &f.db,
        "INSERT INTO mcp_auth_transactions (state_hash, connection_id, user_id, endpoint, issuer, resource, redirect_uri, encrypted_payload, expires_at) VALUES ($1, $2, $3, $4, 'i', 'r', 'u', 'p', 1)",
        format!("newer-{id}"),
        id,
        &f.admin.user_id,
        OTHER_RESOURCE
    )
    .unwrap();
    provider.hold_discovery.store(false, Ordering::SeqCst);
    provider.release.notify_one();
    let error = starting.as_mut().await.err().unwrap();
    drop(starting);
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!(f.pending_sign_ins(id).await, 1, "the newer sign-in remains");
    f.cleanup().await;
}
on_both_databases!(a_start_overtaken_by_a_change_records_nothing);

async fn two_callbacks_with_one_state_exchange_the_code_once(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    for round in 0..5 {
        let connection = oauth(&f, &format!("double {round}"), McpCredentialMode::Shared).await;
        let started = start(&service, &f, &f.admin, &connection).await;
        let before = provider.token_calls.load(Ordering::SeqCst);
        let (first, second) = tokio::join!(
            service.callback(&f.db, &f.admin, callback(&started), &KEY),
            service.callback(&f.db, &f.admin, callback(&started), &KEY),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        assert_eq!(provider.token_calls.load(Ordering::SeqCst), before + 1);
        assert_eq!(f.rows(&connection.connection_id).await, 1);
    }
    f.cleanup().await;
}
on_both_databases!(two_callbacks_with_one_state_exchange_the_code_once);

/// A rejected exchange, and a server that stops mid-exchange, leave a row that
/// cannot be claimed again, which the expiry cleanup removes. A new sign-in
/// then works.
async fn an_unfinished_exchange_is_never_claimed_again(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    for failure in ["rejected", "stopped"] {
        let connection = oauth(&f, failure, McpCredentialMode::Shared).await;
        let id = &connection.connection_id;
        let started = start(&service, &f, &f.admin, &connection).await;
        if failure == "rejected" {
            provider.fail_token.store(true, Ordering::SeqCst);
            refused(&service, &f, &f.admin, callback(&started)).await;
            provider.fail_token.store(false, Ordering::SeqCst);
        } else {
            provider.hold_token.store(true, Ordering::SeqCst);
            {
                let exchange = service.callback(&f.db, &f.admin, callback(&started), &KEY);
                tokio::pin!(exchange);
                tokio::select! {
                    _ = &mut exchange => panic!("callback finished while held"),
                    _ = provider.entered.notified() => {}
                }
            }
            provider.hold_token.store(false, Ordering::SeqCst);
        }
        assert_eq!(f.pending_sign_ins(id).await, 1, "{failure}");
        let calls = provider.token_calls.load(Ordering::SeqCst);
        refused(&service, &f, &f.admin, callback(&started)).await;
        assert_eq!(provider.token_calls.load(Ordering::SeqCst), calls, "{failure}");

        delete_expired_sign_ins(&f.db).await.unwrap();
        assert_eq!(f.pending_sign_ins(id).await, 1, "unexpired rows stay");
        db_execute!(
            &f.db,
            "UPDATE mcp_auth_transactions SET expires_at=$1 WHERE connection_id=$2",
            chrono::Utc::now().timestamp() - 1,
            id
        )
        .unwrap();
        assert!(delete_expired_sign_ins(&f.db).await.unwrap() >= 1);
        assert_eq!(f.pending_sign_ins(id).await, 0, "{failure}");

        let again = start(&service, &f, &f.admin, &connection).await;
        service
            .callback(&f.db, &f.admin, callback(&again), &KEY)
            .await
            .unwrap();
        assert_eq!(f.rows(id).await, 1, "{failure}");
    }
    f.cleanup().await;
}
on_both_databases!(an_unfinished_exchange_is_never_claimed_again);

/// Removed, deactivated or signed out while the code is being exchanged: the
/// credential is not stored.
async fn a_user_change_during_the_exchange_stores_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    provider.hold_token.store(true, Ordering::SeqCst);
    for (number, change) in ["sign out", "deactivate", "remove"].into_iter().enumerate() {
        let connection = oauth(&f, &format!("user {number}"), McpCredentialMode::Private).await;
        let id = &connection.connection_id;
        let user = if number == 2 { &f.b } else { &f.a };
        let started = start(&service, &f, user, &connection).await;
        let mut exchange = Box::pin(service.callback(&f.db, user, callback(&started), &KEY));
        tokio::select! {
            _ = &mut exchange => panic!("callback finished before the change"),
            _ = provider.entered.notified() => {}
        }
        match change {
            "sign out" => clear_own_token(&f.db, user, id).await.unwrap(),
            "deactivate" => {
                db_execute!(
                    &f.db,
                    "UPDATE users SET active = FALSE WHERE user_id = $1",
                    &user.user_id
                )
                .unwrap();
            }
            _ => {
                db_execute!(
                    &f.db,
                    "UPDATE workspace_users SET active = FALSE WHERE workspace_id = $1 AND user_id = $2",
                    &f.ws,
                    &user.user_id
                )
                .unwrap();
            }
        }
        provider.release.notify_one();
        let error = exchange.as_mut().await.err().map(|failure| failure.error);
        drop(exchange);
        assert!(matches!(error, Some(Error::Conflict(_))), "{change}: {error:?}");
        assert_eq!(f.rows(id).await, 0, "{change}");
        if change == "deactivate" {
            db_execute!(
                &f.db,
                "UPDATE users SET active = TRUE WHERE user_id = $1",
                &user.user_id
            )
            .unwrap();
        }
    }
    f.cleanup().await;
}
on_both_databases!(a_user_change_during_the_exchange_stores_nothing);

/// Signing out of one's own credential leaves a pending shared sign-in alone.
async fn clearing_an_own_token_keeps_a_pending_shared_sign_in(f: Fixture) {
    let service = service(Arc::new(Provider::default()));
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    start(&service, &f, &f.admin, &connection).await;
    clear_own_token(&f.db, &f.admin, id).await.unwrap();
    assert_eq!(f.pending_sign_ins(id).await, 1);
    f.cleanup().await;
}
on_both_databases!(clearing_an_own_token_keeps_a_pending_shared_sign_in);
