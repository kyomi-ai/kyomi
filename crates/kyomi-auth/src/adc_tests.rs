// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1019: BigQuery `adc` mode — deployment gating and storage.
//!
//! Env-mutating tests live here (in `kyomi-auth`) because they must use the
//! crate-wide [`crate::test_env::EnvVarGuard`] and never a second lock or
//! `--test-threads=1`. Each test points `GCE_METADATA_HOST` at its own
//! wiremock server and proves Kyomi Cloud never contacts it.

use std::path::PathBuf;

use kyomi_core::datasource_registry::{
    ADC_UNAVAILABLE_ON_KYOMI_CLOUD, DatasourceType, Deployment,
};
use kyomi_core::env_name;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::datasource_service::{CreateDatasourceParams, create_datasource, update_datasource};
use crate::test_env::EnvVarGuard;
use crate::test_support::{seed_user, seed_workspace, sqlite_pool, test_key, test_pool};

/// A temporary ADC file removed on drop (keeps the workspace clean).
struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str, content: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kyomi-adc-test-{tag}-{}-{n}.json",
            std::process::id()
        ));
        std::fs::write(&path, content).expect("write temp ADC file");
        Self(path)
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn empty_cloudsdk_config(tag: &str) -> TempFile {
    // CLOUDSDK_CONFIG is treated as a directory; a non-existent path means
    // the well-known gcloud file is not found.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TempFile(std::env::temp_dir().join(format!(
        "kyomi-empty-cloudsdk-{tag}-{}-{n}",
        std::process::id()
    )))
}

/// A wiremock metadata server that would issue a token if contacted.
async fn metadata_server() -> &'static MockServer {
    metadata_server_with_project(Some("adc-project")).await
}

/// Like [`metadata_server`], optionally answering the project-id lookup.
///
/// The server has its own listener and is never dropped. The driver caches a
/// metadata token for the whole process under `host:port`, and a port handed to
/// a second server (which `MockServer::start`'s pool does) would answer that
/// server's test from the cache.
async fn metadata_server_with_project(project: Option<&str>) -> &'static MockServer {
    let server: &'static MockServer = Box::leak(Box::new(MockServer::builder().start().await));
    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Metadata-Flavor", "Google")
                .set_body_json(json!({
                    "access_token": "adc-token",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })),
        )
        .mount(server)
        .await;
    if let Some(project) = project {
        Mock::given(method("GET"))
            .and(path("/computeMetadata/v1/project/project-id"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Metadata-Flavor", "Google")
                    .set_body_string(project),
            )
            .mount(server)
            .await;
    }
    server
}

fn with_metadata_server(server: &MockServer) -> EnvVarGuard {
    EnvVarGuard::acquire().set(env_name!("GCE_METADATA_HOST"), &server.address().to_string())
}

async fn seed_owner_workspace() -> kyomi_core::DbPool {
    let db = test_pool().await;
    let sq = sqlite_pool(&db);
    seed_user(sq, "owner-adc", "owner-adc@test.local").await;
    seed_workspace(sq, "ws-adc", "owner-adc").await;
    db
}

#[tokio::test]
async fn kyomi_cloud_refuses_adc_on_every_wrapper_before_any_lookup_or_request() {
    let server = metadata_server().await;
    let file = TempFile::new("present", "not json — the refusal must happen before reading it");
    let cloudsdk = empty_cloudsdk_config("wrappers");
    let _env = with_metadata_server(server)
        .set(env_name!("GOOGLE_APPLICATION_CREDENTIALS"), &file.path())
        .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());
    let db = seed_owner_workspace().await;
    let key = test_key();

    // Provider construction wrapper.
    let err = kyomi_datasource_server::create_provider(
        &DatasourceType::BigQuery,
        &json!({"auth_mode": "adc"}),
        &json!({}),
        None,
        Deployment::KyomiCloud,
        None,
    )
    .await
    .err()
    .expect("create_provider must refuse adc on Kyomi Cloud");
    assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);

    // Provider build from parts (query path).
    let err = kyomi_datasource_server::create_provider_from_parts(
        kyomi_datasource_server::ProviderBuildParts {
            datasource_id: "ds-adc-refusal",
            connection_type: "direct",
            connection_config: &json!({"auth_mode": "adc"}),
            datasource_type: DatasourceType::BigQuery,
            credentials: json!({}),
            user_context: None,
            connect_registry: None,
            deployment: Deployment::KyomiCloud,
            managed_datasource: None,
        },
    )
    .await
    .err()
    .expect("create_provider_from_parts must refuse adc on Kyomi Cloud");
    assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);

    // BigQuery catalog / token wrapper.
    let err = kyomi_datasource_server::resolve_bigquery_access(
        &json!({"auth_mode": "adc"}),
        &json!({}),
        None,
        Deployment::KyomiCloud,
    )
    .await
    .expect_err("resolve_bigquery_access must refuse adc on Kyomi Cloud");
    assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);

    // Writes: create with both connection types (Connect included).
    for connection_type in ["direct", "connect"] {
        let err = create_datasource(
            &db,
            CreateDatasourceParams {
                workspace_id: "ws-adc",
                name: "BQ ADC",
                slug: None,
                ds_type: "bigquery",
                connection_config: json!({"auth_mode": "adc"}),
                connection_type: Some(connection_type),
                encryption_key: &key,
                deployment: Deployment::KyomiCloud,
            },
        )
        .await
        .expect_err("create must refuse adc on Kyomi Cloud");
        assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);
    }

    // Seed one self-hosted row, then prove an update to adc is refused on
    // Kyomi Cloud (whatever the stored connection type) and leaves it alone.
    let seeded = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ Enterprise",
            slug: Some("bq-enterprise"),
            ds_type: "bigquery",
            connection_config: json!({
                "auth_mode": "enterprise_oauth",
                "oauth_client_id": "client-id",
                "oauth_client_secret": "client-secret"
            }),
            connection_type: Some("connect"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("self-hosted enterprise row");
    let err = update_datasource(
        &db,
        &seeded.id,
        "ws-adc",
        None,
        None,
        Some(json!({"auth_mode": "adc"})),
        None,
        None,
        &key,
        Deployment::KyomiCloud,
    )
    .await
    .expect_err("update must refuse adc on Kyomi Cloud");
    assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);
    let after = crate::datasource_service::get_datasource(&db, &seeded.id, "ws-adc")
        .await
        .expect("read datasource")
        .expect("row exists");
    assert_eq!(after.connection_config["auth_mode"], "enterprise_oauth");

    // Discover/test-connection on an unsaved config: the service resolves
    // inputs, then create_provider refuses before the driver.
    let req = crate::datasource_service::DiscoveryConnectionRequest {
        user_id: "owner-adc",
        is_admin: true,
        ws_id: "ws-adc",
        datasource_slug: None,
        connection_config: &json!({"auth_mode": "adc"}),
        encryption_key: &key,
        datasource_type: "bigquery",
        deployment: Deployment::KyomiCloud,
        google_client_id: None,
        google_client_secret: None,
        user_email: "owner-adc@test.local".into(),
    };
    let inputs = match crate::datasource_service::resolve_discovery_connection_inputs(&db, req).await
    {
        Ok(inputs) => inputs,
        Err(_) => panic!("input resolution must not fail: it does not reach ADC"),
    };
    let err = kyomi_datasource_server::create_provider(
        &DatasourceType::BigQuery,
        &inputs.connection_config,
        &json!({}),
        inputs.user_context.as_ref(),
        Deployment::KyomiCloud,
        inputs.managed_datasource,
    )
    .await
    .err()
    .expect("discover/test-connection must refuse adc on Kyomi Cloud");
    assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);

    let requests = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled");
    assert!(
        requests.is_empty(),
        "no ADC lookup may happen on Kyomi Cloud, got: {requests:?}"
    );
}

#[tokio::test]
async fn near_miss_auth_mode_values_are_not_adc_in_the_gate_or_the_driver() {
    let server = metadata_server().await;
    let cloudsdk = empty_cloudsdk_config("near-miss");
    let _env = with_metadata_server(server)
        .remove(env_name!("GOOGLE_APPLICATION_CREDENTIALS"))
        .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());

    for config in [
        json!({"auth_mode": "ADC"}),
        json!({"auth_mode": " adc"}),
        json!({"auth_mode": 123}),
        json!({"auth_mode": {"mode": "adc"}}),
    ] {
        let err = kyomi_datasource_server::create_provider(
            &DatasourceType::BigQuery,
            &config,
            &json!({}),
            None,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("{config} has no usable credentials and must error"));
        assert_ne!(
            err.user_message(),
            ADC_UNAVAILABLE_ON_KYOMI_CLOUD,
            "{config} must not be treated as adc by the gate"
        );
        let err = kyomi_datasource_server::resolve_bigquery_access(
            &config,
            &json!({}),
            None,
            Deployment::KyomiCloud,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("{config} must not resolve ADC"));
        assert_ne!(
            err.user_message(),
            ADC_UNAVAILABLE_ON_KYOMI_CLOUD,
            "{config} must not be treated as adc by resolve_bigquery_access"
        );
    }

    let requests = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled");
    assert!(
        requests.is_empty(),
        "near-miss auth_mode values must never reach ADC lookup: {requests:?}"
    );
}

#[tokio::test]
async fn self_hosted_adc_resolves_through_the_metadata_server() {
    let server = metadata_server().await;
    let cloudsdk = empty_cloudsdk_config("self-hosted");
    let _env = with_metadata_server(server)
        .remove(env_name!("GOOGLE_APPLICATION_CREDENTIALS"))
        .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());

    let access = kyomi_datasource_server::resolve_bigquery_access(
        &json!({"auth_mode": "adc"}),
        &json!({}),
        None,
        Deployment::SelfHosted,
    )
    .await
    .expect("self-hosted/personal accepts adc");
    assert_eq!(access.token, "adc-token");
    assert_eq!(access.quota_project, None);

    let requests = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled");
    assert!(
        requests
            .iter()
            .any(|r| r.url.path() == "/computeMetadata/v1/instance/service-accounts/default/token"),
        "self-hosted ADC must reach the metadata server: {requests:?}"
    );
}

/// A later metadata server is never answered from an earlier one's cached token.
#[tokio::test]
async fn each_metadata_server_is_asked_for_its_own_token() {
    let cloudsdk = empty_cloudsdk_config("own-host");

    for round in 0..2 {
        let server = metadata_server().await;
        let _env = with_metadata_server(server)
            .remove(env_name!("GOOGLE_APPLICATION_CREDENTIALS"))
            .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());

        kyomi_datasource_server::resolve_bigquery_access(
            &json!({"auth_mode": "adc"}),
            &json!({}),
            None,
            Deployment::SelfHosted,
        )
        .await
        .expect("self-hosted/personal accepts adc");

        let requests = server
            .received_requests()
            .await
            .expect("wiremock request recording enabled");
        assert!(
            !requests.is_empty(),
            "metadata server {round} was never asked for a token"
        );
    }
}

#[tokio::test]
async fn adc_rest_401_evicts_cached_token_and_surfaces_expired_message() {
    let server = metadata_server().await;
    let cloudsdk = empty_cloudsdk_config("rest-401");
    let _env = with_metadata_server(server)
        .remove(env_name!("GOOGLE_APPLICATION_CREDENTIALS"))
        .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());
    let config = json!({"auth_mode": "adc"});

    let token = kyomi_datasource_server::resolve_bigquery_access(
        &config,
        &json!({}),
        None,
        Deployment::SelfHosted,
    )
    .await
    .expect("self-hosted ADC token from the metadata mock");
    let before = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled")
        .len();

    let bq = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401).set_body_string("token rejected"))
        .mount(&bq)
        .await;
    let url = format!("{}/bigquery/v2/projects/proj/datasets", bq.uri());
    let client = reqwest::Client::new();
    let err = crate::catalog::indexers::bigquery_rest::fetch_bigquery_list_page(
        &client,
        &token,
        &url,
        None,
        "BigQuery datasets list",
    )
    .await
    .expect_err("a 401 must fail");
    assert_eq!(
        err.user_message(),
        "Your gcloud application-default login has expired or been revoked. Run `gcloud auth application-default login`, then try again."
    );

    kyomi_datasource_server::resolve_bigquery_access(
        &config,
        &json!({}),
        None,
        Deployment::SelfHosted,
    )
    .await
    .expect("a fresh token after eviction");
    let after_refresh = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled")
        .len();
    assert!(
        after_refresh > before,
        "the next token request must contact the metadata server again after the 401 evicted the cache entry"
    );
}

#[tokio::test]
async fn adc_provider_build_ignores_stale_per_user_credentials_for_refresh_and_billing() {
    // No project-id answer from the mock metadata server, so the only way a
    // billing project could be resolved is a stale per-user credential —
    // which adc must ignore.
    let server = metadata_server_with_project(None).await;
    let cloudsdk = empty_cloudsdk_config("stale-user-creds");
    let _env = with_metadata_server(server)
        .remove(env_name!("GOOGLE_APPLICATION_CREDENTIALS"))
        .set(env_name!("CLOUDSDK_CONFIG"), &cloudsdk.path());
    let stale = json!({
        "billing_project": "stale-user-billing-project",
        "oauth_refresh_token": "stale-refresh-token",
        "oauth_token_expiry": "2000-01-01T00:00:00Z"
    });
    let config = json!({"auth_mode": "adc"});
    let Err(err) = kyomi_datasource_server::create_provider_from_parts(
        kyomi_datasource_server::ProviderBuildParts {
            datasource_id: "ds-adc-stale",
            connection_type: "direct",
            connection_config: &config,
            datasource_type: DatasourceType::BigQuery,
            credentials: stale,
            user_context: None,
            connect_registry: None,
            deployment: Deployment::SelfHosted,
            managed_datasource: None,
        },
    )
    .await
    else {
        panic!("without billing_project or quota project, adc must ask for a billing project");
    };
    let message = err.user_message();
    assert!(
        message.contains("BigQuery requires a billing project"),
        "stale user credentials must not satisfy the adc billing project: {message}"
    );
    assert!(
        !message.contains("oauth_client_id") && !message.contains("stale-user-billing-project"),
        "stale enterprise OAuth credentials must be ignored by adc: {message}"
    );
}

#[tokio::test]
async fn self_hosted_adc_writes_succeed_and_store_no_secret() {
    let db = seed_owner_workspace().await;
    let key = test_key();

    let created = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ ADC",
            slug: Some("bq-adc"),
            ds_type: "bigquery",
            connection_config: json!({
                "auth_mode": "adc",
                "billing_project": "my-billing-project",
                // Stale/extra secrets must not persist under adc: the mode
                // owns no connection_config field.
                "service_account_json": "{\"type\":\"service_account\",\"private_key\":\"secret-key\"}",
                "oauth_client_id": "stale-client-id",
                "oauth_client_secret": "stale-client-secret"
            }),
            connection_type: Some("direct"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("self-hosted/personal accepts adc");
    assert_eq!(created.connection_config["auth_mode"], "adc");
    assert_eq!(created.connection_config["billing_project"], "my-billing-project");
    let stored = created.connection_config.to_string();
    for forbidden in [
        "service_account_json",
        "oauth_client_id",
        "oauth_client_secret",
        "secret-key",
        "stale-client-secret",
    ] {
        assert!(!stored.contains(forbidden), "stored config must not contain {forbidden}: {stored}");
    }
    let status = crate::datasource_auth_service::check_credential_status(
        "bigquery",
        &created.connection_config,
        None,
        &key,
    );
    assert_eq!(status.credential_status, "shared");

    // Switching an enterprise_oauth datasource to adc strips its OAuth client
    // fields (KYO-702) — including when the edit form omits them.
    let enterprise = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ Enterprise",
            slug: Some("bq-enterprise-switch"),
            ds_type: "bigquery",
            connection_config: json!({
                "auth_mode": "enterprise_oauth",
                "oauth_client_id": "client-id",
                "oauth_client_secret": "client-secret"
            }),
            connection_type: Some("direct"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("create enterprise datasource");
    let switched = update_datasource(
        &db,
        &enterprise.id,
        "ws-adc",
        None,
        None,
        Some(json!({"auth_mode": "adc", "billing_project": "billing-after-switch"})),
        None,
        None,
        &key,
        Deployment::SelfHosted,
    )
    .await
    .expect("switch to adc on self-hosted");
    assert_eq!(switched.connection_config["auth_mode"], "adc");
    assert_eq!(switched.connection_config["billing_project"], "billing-after-switch");
    for forbidden in ["oauth_client_id", "oauth_client_secret", "service_account_json"] {
        assert!(
            switched.connection_config.get(forbidden).is_none(),
            "switching to adc must strip {forbidden}: {}",
            switched.connection_config
        );
    }

    // Switching a service_account datasource to adc strips service_account_json.
    let service_account = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ Service Account",
            slug: Some("bq-sa-switch"),
            ds_type: "bigquery",
            connection_config: json!({
                "auth_mode": "service_account",
                "service_account_json": "{\"type\":\"service_account\",\"client_email\":\"sa@test\",\"private_key\":\"secret\"}"
            }),
            connection_type: Some("direct"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("create service-account datasource");
    let switched = update_datasource(
        &db,
        &service_account.id,
        "ws-adc",
        None,
        None,
        Some(json!({"auth_mode": "adc"})),
        None,
        None,
        &key,
        Deployment::SelfHosted,
    )
    .await
    .expect("switch service_account to adc");
    assert!(
        switched.connection_config.get("service_account_json").is_none(),
        "switching to adc must strip service_account_json: {}",
        switched.connection_config
    );

    // Updating a Connect-type row to adc is also allowed on self-hosted.
    let connect = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ Connect",
            slug: Some("bq-connect-adc"),
            ds_type: "bigquery",
            connection_config: json!({"auth_mode": "service_account", "service_account_json": "{}"}),
            connection_type: Some("connect"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("create connect datasource");
    let updated = update_datasource(
        &db,
        &connect.id,
        "ws-adc",
        None,
        None,
        Some(json!({"auth_mode": "adc"})),
        None,
        None,
        &key,
        Deployment::SelfHosted,
    )
    .await
    .expect("connect-type adc allowed on self-hosted");
    assert_eq!(updated.connection_config["auth_mode"], "adc");
}

#[tokio::test]
async fn writes_refuse_adc_on_kyomi_cloud_for_connect_and_direct() {
    let db = seed_owner_workspace().await;
    let key = test_key();

    for connection_type in ["direct", "connect"] {
        let slug = format!("bq-adc-{connection_type}");
        let err = create_datasource(
            &db,
            CreateDatasourceParams {
                workspace_id: "ws-adc",
                name: "BQ ADC",
                slug: Some(&slug),
                ds_type: "bigquery",
                connection_config: json!({"auth_mode": "adc"}),
                connection_type: Some(connection_type),
                encryption_key: &key,
                deployment: Deployment::KyomiCloud,
            },
        )
        .await
        .expect_err("writes must refuse adc on Kyomi Cloud");
        assert!(matches!(err, kyomi_core::Error::BadRequest(_)));
        assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);
    }
    assert!(
        crate::datasource_service::get_datasource_by_slug(&db, "bq-adc-direct", "ws-adc")
            .await
            .unwrap()
            .is_none()
    );

    // A Connect-type row created on self-hosted is still refused on Kyomi
    // Cloud when updated to adc.
    let connect = create_datasource(
        &db,
        CreateDatasourceParams {
            workspace_id: "ws-adc",
            name: "BQ Connect",
            slug: Some("bq-connect-cloud"),
            ds_type: "bigquery",
            connection_config: json!({"auth_mode": "service_account", "service_account_json": "{}"}),
            connection_type: Some("connect"),
            encryption_key: &key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await
    .expect("seed connect datasource");
    for (deployment, expect_ok) in [(Deployment::KyomiCloud, false), (Deployment::SelfHosted, true)] {
        let result = update_datasource(
            &db,
            &connect.id,
            "ws-adc",
            None,
            None,
            Some(json!({"auth_mode": "adc"})),
            None,
            None,
            &key,
            deployment,
        )
        .await;
        match (result, expect_ok) {
            (Err(e), false) => assert_eq!(e.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD),
            (Ok(_), true) => {}
            (other, _) => panic!("unexpected result for {deployment:?}: {other:?}"),
        }
    }
}
