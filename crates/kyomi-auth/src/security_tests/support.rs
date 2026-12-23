// SPDX-License-Identifier: AGPL-3.0-or-later

//! Databases and local receivers for the security tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kyomi_core::{db_execute, db_fetch_scalar, DbPool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::email_service::EmailService;
use crate::notifications::AdminNoticeRoute;

/// Run a test body against SQLite, and against a Postgres database of its own.
///
/// Its own database because these tests count rows across whole tables.
macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                super::$body(kyomi_test_db::test_pool().await).await;
            }

            #[tokio::test]
            async fn postgres() {
                let name = concat!(module_path!(), "::postgres");
                if let Some(database) =
                    crate::security_tests::support::postgres_database(name).await
                {
                    super::$body(database.pool.clone()).await;
                    database.drop_database().await.expect("drop the test database");
                }
            }
        }
    };
}
pub(super) use on_both_databases;

pub(super) async fn postgres_database(
    test_name: &str,
) -> Option<kyomi_core::test_db::IsolatedTestDatabase> {
    let _ = kyomi_core::constants::load_with_fallback();
    // Says why the server cannot be used, or fails when CI requires it.
    crate::test_pg::postgres_test_pool_or_skip(test_name).await?;
    Some(
        kyomi_core::test_db::IsolatedTestDatabase::create()
            .await
            .expect("create a test database"),
    )
}

pub(super) async fn count(db: &DbPool, sql: &str) -> i64 {
    db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql.to_string())).expect("count")
}

pub(super) async fn execute(db: &DbPool, sql: &str) {
    db_execute!(db, sqlx::AssertSqlSafe(sql.to_string())).expect("execute");
}

/// Wait for a condition that a spawned task will make true.
pub(super) async fn wait_for_count(db: &DbPool, sql: &str, expected: i64) {
    let mut last = -1;
    for _ in 0..500 {
        last = count(db, sql).await;
        if last == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected {expected} from `{sql}`, last saw {last}");
}

/// A Slack webhook receiver.
pub(super) struct Slack {
    server: MockServer,
}

impl Slack {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Self { server }
    }

    pub fn url(&self) -> String {
        format!("{}/webhook", self.server.uri())
    }

    pub async fn messages(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .expect("recording is on")
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }
}

/// One message the mail receiver accepted.
#[derive(Clone, Debug)]
pub(super) struct Mail {
    pub recipient: String,
    /// The raw message with quoted-printable line folding undone.
    pub body: String,
}

/// An SMTP server that requires STARTTLS and keeps what it is sent.
pub(super) struct MailServer {
    port: u16,
    ca_pem: String,
    received: Arc<Mutex<Vec<Mail>>>,
}

impl MailServer {
    pub async fn start() -> Self {
        crate::initialize_tls_provider();
        let ca_key = rcgen::KeyPair::generate().expect("CA key");
        let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("CA params");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).expect("CA certificate");
        let key = rcgen::KeyPair::generate().expect("server key");
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_string()])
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
                let acceptor = acceptor.clone();
                let inbox = inbox.clone();
                tokio::spawn(async move {
                    let mut plain = BufReader::new(socket);
                    plain.write_all(b"220 localhost\r\n").await.ok()?;
                    loop {
                        let line = read_line(&mut plain).await?;
                        if line.starts_with("STARTTLS") {
                            plain.write_all(b"220 go ahead\r\n").await.ok()?;
                            break;
                        }
                        plain
                            .write_all(b"250-localhost\r\n250 STARTTLS\r\n")
                            .await
                            .ok()?;
                    }
                    let tls = acceptor.accept(plain.into_inner()).await.ok()?;
                    serve_session(BufReader::new(tls), inbox).await
                });
            }
        });
        Self {
            port,
            ca_pem: ca.pem(),
            received,
        }
    }

    pub fn service(&self) -> EmailService {
        EmailService::for_server_with_root_certificate(
            "localhost",
            self.port,
            "user",
            "password",
            self.ca_pem.as_bytes(),
        )
        .expect("mail service")
    }

    /// A service pointed at a port with nothing listening.
    pub fn unreachable_service(&self) -> EmailService {
        EmailService::for_server_with_root_certificate(
            "localhost",
            1,
            "user",
            "password",
            self.ca_pem.as_bytes(),
        )
        .expect("mail service")
    }

    pub fn messages(&self) -> Vec<Mail> {
        self.received.lock().expect("inbox").clone()
    }
}

async fn read_line<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Option<String> {
    let mut line = String::new();
    (reader.read_line(&mut line).await.ok()? > 0).then_some(line)
}

async fn serve_session<S>(mut stream: BufReader<S>, inbox: Arc<Mutex<Vec<Mail>>>) -> Option<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut recipient = String::new();
    loop {
        let line = read_line(&mut stream).await?;
        let reply: &[u8] = if line.starts_with("EHLO") {
            b"250-localhost\r\n250 AUTH PLAIN\r\n"
        } else if line.starts_with("AUTH") {
            b"235 ok\r\n"
        } else if line.starts_with("RCPT TO:") {
            recipient = line
                .trim()
                .trim_start_matches("RCPT TO:")
                .trim_matches(['<', '>'])
                .to_string();
            b"250 ok\r\n"
        } else if line.starts_with("DATA") {
            stream.write_all(b"354 send it\r\n").await.ok()?;
            let mut body = String::new();
            loop {
                let line = read_line(&mut stream).await?;
                if line == ".\r\n" {
                    break;
                }
                match line.strip_suffix("=\r\n") {
                    Some(folded) => body.push_str(folded),
                    None => body.push_str(&line),
                }
            }
            inbox.lock().expect("inbox").push(Mail {
                recipient: recipient.clone(),
                body,
            });
            b"250 ok\r\n"
        } else if line.starts_with("QUIT") {
            stream.write_all(b"221 bye\r\n").await.ok()?;
            return Some(());
        } else {
            b"250 ok\r\n"
        };
        stream.write_all(reply).await.ok()?;
    }
}

/// The route a server with this webhook would use; alerts are emailed to
/// `owner@example.com`.
pub(super) fn route(slack_url: Option<String>) -> AdminNoticeRoute {
    let mut config = kyomi_core::Config::test_config();
    config.slack_feedback_webhook_url = slack_url;
    config.support_email = "owner@example.com".to_string();
    config.support_email_set = true;
    AdminNoticeRoute::from_config(&config)
}
