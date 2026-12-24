// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;

async fn a_shared_sign_in_stores_the_shared_credential(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    let started = start(&service, &f, &f.admin, &connection).await;
    assert_eq!(query_param(&started, "resource"), RESOURCE);
    assert_eq!(query_param(&started, "scope"), "read");
    assert_eq!(query_param(&started, "code_challenge_method"), "S256");
    assert_eq!(query_param(&started, "redirect_uri"), format!("{ORIGIN}/api/v1/mcp-connections/oauth/callback"));

    let encrypted: String = db_fetch_scalar!(
        &f.db,
        String,
        "SELECT encrypted_payload FROM mcp_auth_transactions WHERE connection_id=$1",
        id
    )
    .unwrap();
    assert!(!encrypted.contains("verifier") && !encrypted.contains("test-dcr-client"));
    let pending: Pending =
        serde_json::from_str(&crate::encryption::decrypt(&encrypted, &KEY).unwrap()).unwrap();
    assert_eq!(
        query_param(&started, "code_challenge"),
        URL_SAFE_NO_PAD.encode(Sha256::digest(pending.verifier.as_bytes()))
    );
    assert_ne!(pending.verifier, query_param(&started, "state"));

    // Another user, another workspace and an issuer mix-up never consume the
    // state or reach the token endpoint.
    for other in [&f.b, &f.outsider] {
        refused(&service, &f, other, callback(&started)).await;
    }
    let mut wrong = callback(&started);
    wrong.iss = Some("https://other.example.com/tenant".into());
    refused(&service, &f, &f.admin, wrong).await;
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.rows(id).await, 0);

    let return_to = service
        .callback(&f.db, &f.admin, callback(&started), &KEY)
        .await
        .unwrap();
    assert_eq!(return_to, RETURN_TO);
    assert_eq!(f.pending_sign_ins(id).await, 0, "the state is consumed");
    refused(&service, &f, &f.admin, callback(&started)).await;
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 1);

    // One row, with no user: every member uses it.
    let users: Option<(Option<String>, String, bool)> = db_fetch_optional!(
        &f.db,
        (Option<String>, String, bool),
        "SELECT user_id, encrypted_secret, needs_sign_in FROM mcp_connection_credentials WHERE connection_id=$1",
        id
    )
    .unwrap();
    let (user_id, secret, needs_sign_in) = users.unwrap();
    assert_eq!((user_id, needs_sign_in), (None, false));
    assert_eq!(f.rows(id).await, 1);
    assert!(!secret.contains(TOKEN));
    for member in [&f.a, &f.b] {
        let credential = stored_credential(&f, member, &connection).await.unwrap();
        assert_eq!(credential.access_token, TOKEN);
        assert_eq!(credential.resource, RESOURCE);
        assert_eq!(credential.issuer, ISSUER);
        assert_eq!(credential.scopes, vec!["read"]);
        assert_eq!(
            credential.refresh_token.as_deref(),
            Some("test-remote-refresh-token")
        );
    }
    {
        let requests = provider.requests.lock().unwrap();
        let request = requests.iter().find(|r| r.url.ends_with("/token")).unwrap();
        let form = url::form_urlencoded::parse(&request.body).collect::<BTreeMap<_, _>>();
        assert_eq!(form.get("resource").unwrap(), RESOURCE);
        assert_eq!(form.get("code_verifier").unwrap().as_ref(), pending.verifier);
        assert_eq!(
            request.content_type.as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        assert!(!form.contains_key("scope"));
    }
    f.cleanup().await;
}
on_both_databases!(a_shared_sign_in_stores_the_shared_credential);

/// A server at the root advertises its resource without a trailing slash.
async fn a_server_at_the_root_can_be_signed_in_to(f: Fixture) {
    let provider = Arc::new(Provider::default());
    provider.root_resource.store(true, Ordering::SeqCst);
    let service = service(provider.clone());
    let connection = create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        NewMcpConnection {
            name: "Root".into(),
            slug: None,
            endpoint: ROOT_RESOURCE.into(),
            auth_kind: McpAuthKind::Oauth,
            credential_mode: McpCredentialMode::Shared,
        },
    )
    .await
    .unwrap();
    let mut asked = input();
    asked.resource = ROOT_RESOURCE.into();
    let started = service
        .start(&f.db, &f.admin, &connection.connection_id, asked, &KEY)
        .await
        .unwrap();
    assert_eq!(query_param(&started, "resource"), ROOT_RESOURCE);
    service
        .callback(&f.db, &f.admin, callback(&started), &KEY)
        .await
        .unwrap();
    let credential = stored_credential(&f, &f.a, &connection).await.unwrap();
    assert_eq!(credential.resource, ROOT_RESOURCE);
    f.cleanup().await;
}
on_both_databases!(a_server_at_the_root_can_be_signed_in_to);

async fn a_private_sign_in_stores_only_that_members_credential(f: Fixture) {
    let service = service(Arc::new(Provider::default()));
    let connection = oauth(&f, "Private", McpCredentialMode::Private).await;
    let id = &connection.connection_id;
    let a = start(&service, &f, &f.a, &connection).await;
    let b = start(&service, &f, &f.b, &connection).await;
    assert_eq!(f.pending_sign_ins(id).await, 2, "members do not cancel each other");
    refused(&service, &f, &f.b, callback(&a)).await;
    refused(&service, &f, &f.a, callback(&b)).await;
    service
        .callback(&f.db, &f.a, callback(&a), &KEY)
        .await
        .unwrap();
    assert_eq!(
        stored_credential(&f, &f.a, &connection).await.unwrap().access_token,
        TOKEN
    );
    for other in [&f.b, &f.admin] {
        assert!(stored_credential(&f, other, &connection).await.is_none());
    }
    assert_eq!(f.rows(id).await, 1);
    f.cleanup().await;
}
on_both_databases!(a_private_sign_in_stores_only_that_members_credential);

async fn the_shared_sign_in_needs_permission(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "Shared", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    let error = service.discover(&f.db, &f.a, id).await.err().unwrap();
    assert!(matches!(error, Error::Forbidden(_)), "{error:?}");
    let error = service
        .start(&f.db, &f.a, id, input(), &KEY)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::Forbidden(_)), "{error:?}");
    let error = service
        .start(&f.db, &f.outsider, id, input(), &KEY)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(f.pending_sign_ins(id).await, 0);

    // An admin who lost the role between start and callback cannot finish.
    let started = start(&service, &f, &f.admin, &connection).await;
    let mut demoted = f.admin.clone();
    demoted.workspace.workspace_roles = vec![kyomi_core::enums::WorkspaceRole::WorkspaceUser];
    let error = refused(&service, &f, &demoted, callback(&started)).await;
    assert!(matches!(error, Error::Forbidden(_)), "{error:?}");
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.rows(id).await, 0);
    f.cleanup().await;
}
on_both_databases!(the_shared_sign_in_needs_permission);

async fn a_removed_or_deactivated_user_cannot_finish(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "Private", McpCredentialMode::Private).await;
    let id = &connection.connection_id;
    let a = start(&service, &f, &f.a, &connection).await;
    let b = start(&service, &f, &f.b, &connection).await;
    db_execute!(
        &f.db,
        "UPDATE users SET active = FALSE WHERE user_id = $1",
        &f.a.user_id
    )
    .unwrap();
    db_execute!(
        &f.db,
        "UPDATE workspace_users SET active = FALSE WHERE workspace_id = $1 AND user_id = $2",
        &f.ws,
        &f.b.user_id
    )
    .unwrap();
    refused(&service, &f, &f.a, callback(&a)).await;
    refused(&service, &f, &f.b, callback(&b)).await;
    assert!(
        service
            .start(&f.db, &f.a, id, input(), &KEY)
            .await
            .is_err()
    );
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.rows(id).await, 0);
    f.cleanup().await;
}
on_both_databases!(a_removed_or_deactivated_user_cannot_finish);

async fn failed_callbacks_store_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    for scenario in ["denied", "missing-issuer", "missing-code", "expired", "over-scoped"] {
        let connection = oauth(&f, scenario, McpCredentialMode::Shared).await;
        let id = &connection.connection_id;
        let started = start(&service, &f, &f.admin, &connection).await;
        let before = provider.token_calls.load(Ordering::SeqCst);
        let mut query = callback(&started);
        match scenario {
            "denied" => {
                query.error = Some("access_denied with remote secret".into());
                query.code = None;
            }
            "missing-issuer" => query.iss = None,
            "missing-code" => query.code = None,
            "expired" => {
                db_execute!(
                    &f.db,
                    "UPDATE mcp_auth_transactions SET expires_at=$1 WHERE connection_id=$2",
                    chrono::Utc::now().timestamp() - 1,
                    id
                )
                .unwrap();
            }
            "over-scoped" => provider.over_scoped.store(true, Ordering::SeqCst),
            _ => unreachable!(),
        }
        refused(&service, &f, &f.admin, query).await;
        assert_eq!(
            provider.token_calls.load(Ordering::SeqCst),
            before + usize::from(scenario == "over-scoped"),
            "{scenario}"
        );
        assert_eq!(f.rows(id).await, 0, "{scenario}");
        provider.over_scoped.store(false, Ordering::SeqCst);
    }
    let short = McpOAuthCallback {
        state: "short".into(),
        ..Default::default()
    };
    refused(&service, &f, &f.admin, short).await;
    f.cleanup().await;
}
on_both_databases!(failed_callbacks_store_nothing);

async fn refused_requests_never_start_a_sign_in(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    // Discovery failures.
    for (number, flag) in [
        &provider.unsupported,
        &provider.bad_issuer,
        &provider.bad_resource,
        &provider.malicious_endpoint,
    ]
    .into_iter()
    .enumerate()
    {
        flag.store(true, Ordering::SeqCst);
        let connection = oauth(&f, &format!("rejected {number}"), McpCredentialMode::Shared).await;
        let id = &connection.connection_id;
        assert!(service.discover(&f.db, &f.admin, id).await.is_err());
        assert!(
            service
                .start(&f.db, &f.admin, id, input(), &KEY)
                .await
                .is_err()
        );
        assert_eq!(f.pending_sign_ins(id).await, 0);
        flag.store(false, Ordering::SeqCst);
    }
    // Consent, scope, return path, issuer and address checks.
    let connection = oauth(&f, "consent", McpCredentialMode::Shared).await;
    let id = &connection.connection_id;
    let mut requests: Vec<StartMcpOAuth> = (0..6).map(|_| input()).collect();
    requests[0].consent = false;
    requests[1].scopes = vec!["admin".into()];
    requests[2].scopes = vec![];
    requests[3].return_to = "//evil.example.com".into();
    requests[4].issuer = "https://other.example.com".into();
    requests[5].resource = "https://resource.example.com/other".into();
    for request in requests {
        assert!(
            service
                .start(&f.db, &f.admin, id, request, &KEY)
                .await
                .is_err()
        );
        assert_eq!(f.pending_sign_ins(id).await, 0);
    }
    // Connections that do not use OAuth make no outbound request at all.
    let before = provider.requests.lock().unwrap().len();
    for kind in [McpAuthKind::None, McpAuthKind::Bearer] {
        let connection = new_connection(&f, kind.as_str(), McpCredentialMode::Shared, kind).await;
        let id = &connection.connection_id;
        assert!(service.discover(&f.db, &f.admin, id).await.is_err());
        assert!(
            service
                .start(&f.db, &f.admin, id, input(), &KEY)
                .await
                .is_err()
        );
    }
    assert_eq!(provider.requests.lock().unwrap().len(), before);
    f.cleanup().await;
}
on_both_databases!(refused_requests_never_start_a_sign_in);

#[test]
fn stored_credentials_make_headers_only_for_their_own_server() {
    let secret = McpSecret(
        serde_json::to_string(&Credential {
            access_token: TOKEN.into(),
            refresh_token: None,
            issuer: ISSUER.into(),
            resource: RESOURCE.into(),
            token_endpoint: "https://accounts.example.com/token".into(),
            client_id: "client".into(),
            client_secret: None,
            auth_method: "none".into(),
            scopes: vec![],
            expires_at: None,
        })
        .unwrap(),
    );
    assert_eq!(
        authorization_from_secret(McpAuthKind::Oauth, RESOURCE, Some(&secret)).unwrap(),
        Some(format!("Bearer {TOKEN}"))
    );
    assert!(
        authorization_from_secret(
            McpAuthKind::Oauth,
            "https://other.example.com/mcp",
            Some(&secret)
        )
        .is_err()
    );
    assert!(authorization_from_secret(McpAuthKind::Oauth, RESOURCE, None).is_err());
    assert_eq!(
        authorization_from_secret(McpAuthKind::None, RESOURCE, None).unwrap(),
        None
    );
    let token = McpSecret("static-token".into());
    assert_eq!(
        authorization_from_secret(McpAuthKind::Bearer, RESOURCE, Some(&token)).unwrap(),
        Some("Bearer static-token".into())
    );
}

/// The consent said whose sign-in it was. A connection that changed mode since
/// must not take that sign-in as the other kind.
async fn a_consent_for_the_other_mode_starts_nothing(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    for (number, (mode, consented)) in [
        (McpCredentialMode::Shared, McpCredentialMode::Private),
        (McpCredentialMode::Private, McpCredentialMode::Shared),
    ]
    .into_iter()
    .enumerate()
    {
        let connection = oauth(&f, &format!("other mode {number}"), mode).await;
        let consent = StartMcpOAuth {
            credential_mode: consented,
            ..input()
        };
        let refusal = service
            .start(&f.db, &f.admin, &connection.connection_id, consent, &KEY)
            .await
            .err();
        assert!(matches!(refusal, Some(Error::Conflict(_))), "{refusal:?}");
    }
}
on_both_databases!(a_consent_for_the_other_mode_starts_nothing);

/// A provider that never answers the exchange must not strand the person: the
/// failure still says where the sign-in started.
async fn a_callback_that_runs_out_of_time_still_returns(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let mut service = service(provider.clone());
    let connection = oauth(&f, "Slow", McpCredentialMode::Private).await;
    let started = start(&service, &f, &f.a, &connection).await;
    provider.hold_token.store(true, Ordering::SeqCst);
    service.deadline = std::time::Duration::from_secs(2);
    let failure = service
        .callback(&f.db, &f.a, callback(&started), &KEY)
        .await
        .unwrap_err();
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 1);
    assert_eq!(failure.return_to.as_deref(), Some(RETURN_TO));
    assert_eq!(f.rows(&connection.connection_id).await, 0);
}
on_both_databases!(a_callback_that_runs_out_of_time_still_returns);
