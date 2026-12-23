// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1032: the desktop app's one local user, provisioned as at startup, can
//! add an MCP connection, store a token for it and resolve that token.
use axum::extract::FromRequestParts;
use kyomi_auth::mcp_connection_oauth::{McpAuthorizationError, McpAuthorizer};
use kyomi_auth::mcp_connection_service::{
    create_connection, set_own_token, set_shared_token, update_connection,
};
use kyomi_auth::middleware::{AuthState, AuthUser};
use kyomi_core::DbPool;
use kyomi_core::datasource_registry::Deployment;
use kyomi_types::mcp_connection::{
    McpAuthKind, McpConnectionUpdate, McpCredentialMode, NewMcpConnection,
};

#[tokio::test]
async fn the_local_user_resolves_its_own_mcp_credentials() {
    let _ = kyomi_core::constants::load_with_fallback();
    let dir = std::env::temp_dir().join(format!("kyo1032-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let db = DbPool::connect(&format!("sqlite://{}/kyomi.db?mode=rwc", dir.display()))
        .await
        .unwrap();
    kyomi_server::auto_provision_personal_mode(&db)
        .await
        .unwrap();

    let state = AuthState {
        db: db.clone(),
        jwt_secret: "unused-in-personal-mode".into(),
        is_personal: true,
        self_hosted: true,
    };
    let mut parts = axum::http::Request::builder()
        .body(())
        .unwrap()
        .into_parts()
        .0;
    let auth = AuthUser::from_request_parts(&mut parts, &state)
        .await
        .unwrap();
    let workspace_id = auth.workspace.workspace_id.clone().unwrap();

    let connection = create_connection(
        &db,
        &auth,
        Deployment::SelfHosted,
        NewMcpConnection {
            name: "Local tools".into(),
            slug: None,
            endpoint: "http://localhost:4000/mcp".into(),
            auth_kind: McpAuthKind::Bearer,
            credential_mode: McpCredentialMode::Shared,
        },
    )
    .await
    .unwrap();
    let (id, endpoint) = (&connection.connection_id, &connection.endpoint);
    let key = [3u8; 32];
    let authorizer = McpAuthorizer::production(Deployment::KyomiCloud).unwrap();
    let token = async || {
        match authorizer
            .authorization(&db, &workspace_id, &auth.user_id, id, &key)
            .await
        {
            Ok(authorization) => authorization.header,
            Err(McpAuthorizationError::NotSignedIn) => None,
            Err(error) => panic!("{error}"),
        }
    };

    set_shared_token(&db, &auth, id, endpoint, "shared-token", &key)
        .await
        .unwrap();
    assert_eq!(token().await.as_deref(), Some("Bearer shared-token"));
    let private = McpConnectionUpdate {
        name: connection.name.clone(),
        slug: None,
        endpoint: endpoint.clone(),
        auth_kind: McpAuthKind::Bearer,
        credential_mode: McpCredentialMode::Private,
        loaded: connection.settings(),
    };
    update_connection(&db, &auth, Deployment::SelfHosted, id, private)
        .await
        .unwrap();
    set_own_token(&db, &auth, id, endpoint, "own-token", &key)
        .await
        .unwrap();
    assert_eq!(token().await.as_deref(), Some("Bearer own-token"));

    std::fs::remove_dir_all(dir).unwrap();
}
