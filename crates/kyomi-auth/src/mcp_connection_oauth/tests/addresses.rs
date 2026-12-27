// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which addresses of Kyomi's own, of the MCP server and of its authorization
//! server are accepted on each deployment.
use super::*;

/// The desktop app and a local self-hosted server: sign-in completes through
/// dynamic registration, whatever else the provider or operator offers.
async fn loopback_http_origins_complete_with_dynamic_registration(f: Fixture) {
    for (number, origin) in [
        "http://localhost:3000",
        "http://127.0.0.1:51234",
        "http://[::1]:3000",
    ]
    .into_iter()
    .enumerate()
    {
        let provider = Arc::new(Provider::default());
        provider.cimd.store(true, Ordering::SeqCst);
        let mut settings = settings_for(origin);
        settings.registered_clients.insert(
            ISSUER.into(),
            RegisteredClient {
                client_id: "test-pre-registered".into(),
                client_secret: None,
                token_endpoint_auth_method: "none".into(),
            },
        );
        let service = OAuthService::new(provider.clone(), settings);
        let connection = oauth(&f, &format!("loopback {number}"), McpCredentialMode::Private).await;
        let id = &connection.connection_id;
        let discovery = service.discover(&f.db, &f.a, id).await.unwrap();
        assert_eq!(discovery.registration, "dynamic_registration");
        let started = start(&service, &f, &f.a, &connection).await;
        let redirect = format!("{origin}/api/v1/mcp-connections/oauth/callback");
        assert_eq!(query_param(&started, "redirect_uri"), redirect);
        assert_eq!(query_param(&started, "client_id"), "test-dcr-client");
        {
            let requests = provider.requests.lock().unwrap();
            let register = requests.iter().find(|r| r.url.ends_with("/register")).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&register.body).unwrap();
            assert_eq!(body["application_type"], "native");
            assert_eq!(body["redirect_uris"], serde_json::json!([redirect]));
            assert_eq!(body["client_name"], "Kyomi");
        }
        service
            .callback(&f.db, &f.a, callback(&started), &KEY)
            .await
            .unwrap();
        assert!(stored_credential(&f, &f.a, &connection).await.is_some());

        // Without dynamic registration there is no way to sign in.
        provider.unsupported.store(true, Ordering::SeqCst);
        let error = service.discover(&f.db, &f.a, id).await.err().unwrap();
        assert!(error.to_string().contains("dynamic registration"), "{error}");
    }
    f.cleanup().await;
}
on_both_databases!(loopback_http_origins_complete_with_dynamic_registration);

async fn a_public_origin_registers_a_web_client(f: Fixture) {
    let provider = Arc::new(Provider::default());
    let service = service(provider.clone());
    let connection = oauth(&f, "web", McpCredentialMode::Shared).await;
    start(&service, &f, &f.admin, &connection).await;
    {
        let requests = provider.requests.lock().unwrap();
        let register = requests.iter().find(|r| r.url.ends_with("/register")).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&register.body).unwrap();
        assert_eq!(body["application_type"], "web");
    }
    f.cleanup().await;
}
on_both_databases!(a_public_origin_registers_a_web_client);

async fn an_http_authorization_server_is_refused_on_every_deployment(f: Fixture) {
    let provider = Arc::new(Provider::default());
    provider.http_authorization_server.store(true, Ordering::SeqCst);
    let connection = oauth(&f, "http issuer", McpCredentialMode::Shared).await;
    for deployment in [Deployment::KyomiCloud, Deployment::SelfHosted] {
        let service = OAuthService::new(
            provider.clone(),
            OAuthSettings::new(ORIGIN, deployment).unwrap(),
        );
        let id = &connection.connection_id;
        assert!(service.discover(&f.db, &f.admin, id).await.is_err());
        let mut request = input();
        request.issuer = "http://accounts.example.com/tenant".into();
        assert!(
            service
                .start(&f.db, &f.admin, id, request, &KEY)
                .await
                .is_err()
        );
        assert_eq!(f.pending_sign_ins(id).await, 0);
        // Nor may an OAuth connection's own server be http.
        let mut new = NewMcpConnection {
            name: format!("http server {deployment:?}"),
            slug: None,
            endpoint: "http://resource.example.com/mcp".into(),
            auth_kind: McpAuthKind::Oauth,
            credential_mode: McpCredentialMode::Shared,
        };
        assert!(
            create_connection(&f.db, &f.admin, deployment, new.clone())
                .await
                .is_err()
        );
        new.endpoint = "http://localhost:8080/mcp".into();
        assert!(
            create_connection(&f.db, &f.admin, deployment, new)
                .await
                .is_err()
        );
    }
    f.cleanup().await;
}
on_both_databases!(an_http_authorization_server_is_refused_on_every_deployment);

#[test]
fn kyomis_own_address_is_https_or_self_hosted_loopback() {
    for deployment in [Deployment::KyomiCloud, Deployment::SelfHosted] {
        assert!(OAuthSettings::new(ORIGIN, deployment).is_ok());
        for refused in [
            "http://example.internal",
            "http://192.168.1.10:3000",
            "http://localhost.example.com",
            "ftp://localhost",
            "https://kyomi.example.com/path",
            "https://user@example.com",
            "https://kyomi.example.com/?a=b",
        ] {
            assert!(
                OAuthSettings::new(refused, deployment).is_err(),
                "{refused} on {deployment:?}"
            );
        }
    }
    for loopback in ["http://localhost:3000", "http://127.0.0.1:3000"] {
        assert!(OAuthSettings::new(loopback, Deployment::SelfHosted).is_ok());
        assert!(OAuthSettings::new(loopback, Deployment::KyomiCloud).is_err());
    }
    let local = OAuthSettings::from_deployment("http://localhost:3000", Deployment::SelfHosted)
        .unwrap();
    assert!(local.client_metadata_url.is_none());
}

/// The production transport reaches an HTTPS server on a private address only
/// when the deployment allows it. The listener records whether a connection
/// arrived; the TLS handshake itself fails, which is irrelevant here.
#[tokio::test]
async fn private_https_servers_are_reachable_only_when_self_hosted() {
    for (deployment, reached) in [
        (Deployment::SelfHosted, true),
        (Deployment::KyomiCloud, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "https://127.0.0.1:{}/metadata",
            listener.local_addr().unwrap().port()
        );
        let service = OAuthService::new(
            McpAuthorizer::production(deployment).unwrap().transport(),
            OAuthSettings::new(ORIGIN, deployment).unwrap(),
        );
        let accepted = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .is_ok()
        });
        assert!(service.document::<serde_json::Value>(&url).await.is_err());
        assert_eq!(accepted.await.unwrap(), reached, "{deployment:?}");
    }
}
