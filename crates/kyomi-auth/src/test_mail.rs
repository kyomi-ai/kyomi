// SPDX-License-Identifier: AGPL-3.0-or-later

//! A local mail receiver for tests: the real STARTTLS exchange, on
//! `127.0.0.1`, keeping what it is sent.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

use crate::email_service::EmailService;

/// One message the mail receiver accepted.
#[derive(Clone, Debug)]
pub struct Mail {
    pub recipient: String,
    /// The raw message with quoted-printable line folding undone.
    pub body: String,
}

/// An SMTP server that requires STARTTLS and keeps what it is sent.
pub struct MailServer {
    port: u16,
    ca_pem: String,
    received: Arc<Mutex<Vec<Mail>>>,
    silent_connected: Arc<Notify>,
}

impl MailServer {
    pub async fn start() -> Self {
        Self::start_with(std::time::Duration::ZERO, false, 0).await
    }

    /// A receiver that refuses the message with a 550 reply.
    pub async fn start_refusing() -> Self {
        Self::start_with(std::time::Duration::ZERO, true, 0).await
    }

    /// A receiver that accepts the message only after `delay`.
    pub async fn start_delayed(delay: std::time::Duration) -> Self {
        Self::start_with(delay, false, 0).await
    }

    /// A receiver that accepts the TCP connection and never answers.
    pub async fn start_silent() -> Self {
        Self::start_with(std::time::Duration::ZERO, false, usize::MAX).await
    }

    /// A receiver whose first connection is silent and later ones work.
    pub async fn start_silent_once() -> Self {
        Self::start_with(std::time::Duration::ZERO, false, 1).await
    }

    async fn start_with(
        delay: std::time::Duration,
        refuse: bool,
        silent_connections: usize,
    ) -> Self {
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
        let silent_connected = Arc::new(Notify::new());
        let connected = silent_connected.clone();
        let silent_remaining = AtomicUsize::new(silent_connections);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let inbox = inbox.clone();
                let connected = connected.clone();
                let silent = silent_remaining
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
                tokio::spawn(async move {
                    if silent {
                        connected.notify_one();
                        std::future::pending::<()>().await;
                        return None;
                    }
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
                    serve_session(BufReader::new(tls), inbox, delay, refuse).await
                });
            }
        });
        Self {
            port,
            ca_pem: ca.pem(),
            received,
            silent_connected,
        }
    }

    /// Wait until a silently held connection has been accepted.
    pub async fn wait_for_silent_connection(&self) {
        self.silent_connected.notified().await;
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

async fn serve_session<S>(
    mut stream: BufReader<S>,
    inbox: Arc<Mutex<Vec<Mail>>>,
    delay: std::time::Duration,
    refuse: bool,
) -> Option<()>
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
            if refuse {
                b"550 message refused\r\n"
            } else {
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
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                inbox.lock().expect("inbox").push(Mail {
                    recipient: recipient.clone(),
                    body,
                });
                b"250 ok\r\n"
            }
        } else if line.starts_with("QUIT") {
            stream.write_all(b"221 bye\r\n").await.ok()?;
            return Some(());
        } else {
            b"250 ok\r\n"
        };
        stream.write_all(reply).await.ok()?;
    }
}
