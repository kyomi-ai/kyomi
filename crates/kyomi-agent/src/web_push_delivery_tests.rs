// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1058: delivery against a stand-in push service.
//!
//! A local TLS server takes the push service's place (the client resolves the
//! vendor's host name to it), so the real sender runs: the stored row, the
//! encryption the browser must be able to open, and what each answer from the
//! push service does to the row.

use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use kyomi_core::DbPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use web_push_native::jwt_simple::prelude::ES256KeyPair;
use web_push_native::p256::SecretKey;
use web_push_native::Auth;

use crate::web_push::{send_push_notifications, PushPayload, VapidConfig};

const HOST: &str = "fcm.googleapis.com";
const BROWSER_PRIVATE: [u8; 32] = [7; 32];
const BROWSER_AUTH: [u8; 16] = [9; 16];

struct PushRequest {
    headers: String,
    body: Vec<u8>,
}

struct PushService {
    port: u16,
    ca: reqwest::Certificate,
    received: Arc<Mutex<Vec<PushRequest>>>,
}

impl PushService {
    /// A push service that answers every request with `status`.
    async fn start(status: &'static str) -> Self {
        let ca_key = rcgen::KeyPair::generate().expect("CA key");
        let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("CA params");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).expect("CA certificate");
        let key = rcgen::KeyPair::generate().expect("server key");
        let certificate = rcgen::CertificateParams::new(vec![HOST.to_string()])
            .expect("server params")
            .signed_by(&key, &ca, &ca_key)
            .expect("server certificate");
        let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let inbox = received.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    continue;
                };
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).await.expect("read request");
                    assert!(n > 0, "request ended early");
                    bytes.extend_from_slice(&chunk[..n]);
                    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .and_then(|v| v.trim().parse().ok())
                        .expect("content length");
                    if bytes.len() >= end + 4 + length {
                        inbox.lock().expect("inbox").push(PushRequest {
                            headers,
                            body: bytes[end + 4..end + 4 + length].to_vec(),
                        });
                        break;
                    }
                }
                let response =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                let _ = stream.shutdown().await;
            }
        });

        Self {
            port,
            ca: reqwest::Certificate::from_pem(ca.pem().as_bytes()).expect("CA"),
            received,
        }
    }

    fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .add_root_certificate(self.ca.clone())
            .resolve(HOST, ([127, 0, 0, 1], self.port).into())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client")
    }

    fn endpoint(&self) -> String {
        format!("https://{HOST}:{}/fcm/send/device", self.port)
    }
}

async fn database_with_device(endpoint: &str) -> DbPool {
    let db = kyomi_test_db::test_pool().await;
    let sqlite = kyomi_test_db::sqlite_pool(&db);
    kyomi_test_db::seed_user(sqlite, "u1", "u1@test.local").await;
    let public = SecretKey::from_slice(&BROWSER_PRIVATE)
        .expect("browser key")
        .public_key();
    let p256dh = URL_SAFE_NO_PAD.encode(web_push_native::p256::elliptic_curve::sec1::ToSec1Point::to_sec1_point(&public, false).as_bytes());
    sqlx::query(
        "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth, session_family_id) \
         VALUES ('u1', $1, $2, $3, 'fam')",
    )
    .bind(endpoint)
    .bind(p256dh)
    .bind(URL_SAFE_NO_PAD.encode(BROWSER_AUTH))
    .execute(sqlite)
    .await
    .expect("seed device");
    db
}

fn vapid() -> VapidConfig {
    VapidConfig {
        key_pair: ES256KeyPair::generate(),
        contact: "mailto:test@example.com".to_string(),
    }
}

fn payload() -> PushPayload {
    PushPayload {
        notification_type: "watch_alert".into(),
        execution_id: 7,
        title: "Revenue Monitor".into(),
        body: "Revenue dropped".into(),
        url: "/inbox?alert=7&workspace=ws-1".into(),
    }
}

async fn devices(db: &DbPool) -> Vec<(bool,)> {
    sqlx::query_as("SELECT last_used_at IS NOT NULL FROM push_subscriptions")
        .fetch_all(kyomi_test_db::sqlite_pool(db))
        .await
        .expect("devices")
}

#[tokio::test]
async fn delivers_a_message_only_the_browser_can_read() {
    let service = PushService::start("201 Created").await;
    let db = database_with_device(&service.endpoint()).await;

    let sent = send_push_notifications(&db, &service.client(), &vapid(), "u1", &payload()).await;

    assert_eq!(sent, 1);
    assert_eq!(devices(&db).await, vec![(true,)]);
    let received = service.received.lock().expect("inbox");
    let request = &received[0];
    assert!(request.headers.starts_with("post /fcm/send/device "));
    assert!(request.headers.contains("authorization: vapid t="));
    assert!(request.headers.contains("content-encoding: aes128gcm"));
    assert!(request.headers.contains("ttl: "));
    let opened = web_push_native::decrypt(
        request.body.clone(),
        &SecretKey::from_slice(&BROWSER_PRIVATE).expect("browser key"),
        &Auth::from(BROWSER_AUTH),
    )
    .expect("the browser can decrypt it");
    let message: serde_json::Value = serde_json::from_slice(&opened).expect("JSON");
    assert_eq!(
        message,
        serde_json::json!({
            "type": "watch_alert",
            "execution_id": 7,
            "title": "Revenue Monitor",
            "body": "Revenue dropped",
            "url": "/inbox?alert=7&workspace=ws-1",
        })
    );
}

#[tokio::test]
async fn an_expired_subscription_is_removed() {
    for status in ["410 Gone", "404 Not Found"] {
        let service = PushService::start(status).await;
        let db = database_with_device(&service.endpoint()).await;

        let sent = send_push_notifications(&db, &service.client(), &vapid(), "u1", &payload()).await;

        assert_eq!(sent, 0);
        assert!(devices(&db).await.is_empty(), "{status}");
    }
}

#[tokio::test]
async fn a_failing_push_service_never_removes_the_device() {
    let service = PushService::start("503 Service Unavailable").await;
    let db = database_with_device(&service.endpoint()).await;

    for _ in 0..10 {
        send_push_notifications(&db, &service.client(), &vapid(), "u1", &payload()).await;
    }

    assert_eq!(devices(&db).await, vec![(false,)]);
}
