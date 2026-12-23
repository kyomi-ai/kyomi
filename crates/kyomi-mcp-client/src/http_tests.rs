// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use axum::{Router, response::IntoResponse, routing::any};
use std::sync::atomic::{AtomicUsize, Ordering};

fn request(url: String) -> HttpRequest {
    HttpRequest {
        method: Method::POST,
        url,
        authorization: Some("Bearer synthetic-fixture".into()),
        content_type: Some("application/json".into()),
        body: br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_vec(),
        mcp_headers: Vec::new(),
    }
}
async fn server(
    response: impl IntoResponse + Clone + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/mcp",
        any(move || {
            let response = response.clone();
            async move { response }
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}
fn fixture_client(limits: Limits) -> SafeHttpClient {
    let mut client = SafeHttpClient::new(limits, DeploymentPolicy::default()).unwrap();
    client.test_http = true;
    client
}
#[tokio::test]
async fn real_http_returns_the_body_and_challenge_headers() {
    let (url, handle) = server((
        [
            ("content-type", "application/json"),
            (
                "www-authenticate",
                "Bearer resource_metadata=\"https://example.com/meta\"",
            ),
        ],
        "{}",
    ))
    .await;
    let response = fixture_client(Limits::default())
        .execute(request(url.clone()))
        .await
        .unwrap();
    assert_eq!(response.body, b"{}");
    assert!(
        response
            .www_authenticate
            .unwrap()
            .contains("resource_metadata")
    );
    handle.abort();
}
#[tokio::test]
async fn redirects_never_forward_credentials() {
    let (url, handle) = server((
        axum::http::StatusCode::FOUND,
        [("location", "https://example.com/stolen")],
        "",
    ))
    .await;
    assert_eq!(
        fixture_client(Limits::default())
            .execute(request(url))
            .await
            .err()
            .unwrap()
            .kind,
        K::Redirect
    );
    handle.abort();
}
#[tokio::test]
async fn sse_final_response_without_eof() {
    let frame = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
    let app = Router::new().route(
        "/mcp",
        any(move || async move {
            let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(frame) })
                .chain(futures_util::stream::pending());
            (
                [("content-type", "text/event-stream")],
                axum::body::Body::from_stream(stream),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let response = fixture_client(Limits::default())
        .execute(request(url))
        .await
        .unwrap();
    assert_eq!(response.body, frame.as_bytes());
    handle.abort();
}
struct AnswerResolver {
    answers: Vec<SocketAddr>,
    calls: AtomicUsize,
}
#[async_trait]
impl Resolver for AnswerResolver {
    async fn resolve(&self, _: &str, _: u16) -> Result<Vec<SocketAddr>, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.answers.clone())
    }
}
#[tokio::test]
async fn blocked_dns_answers_never_connect_and_are_checked_every_time() {
    for addresses in [
        vec![SocketAddr::from(([127, 0, 0, 1], 443))],
        vec![
            SocketAddr::from(([192, 0, 2, 1], 443)),
            SocketAddr::from(([10, 0, 0, 1], 443)),
        ],
        Vec::new(),
    ] {
        let resolver = Arc::new(AnswerResolver {
            answers: addresses,
            calls: AtomicUsize::new(0),
        });
        let client = SafeHttpClient::with_resolver(
            Limits::default(),
            DeploymentPolicy::default(),
            resolver.clone(),
        )
        .unwrap();
        for _ in 0..2 {
            let error = client
                .execute(request("https://mcp.example.com/mcp".into()))
                .await
                .err()
                .unwrap();
            assert_eq!(error.kind, K::UnsafeUrl);
            assert_eq!(error.dispatch, D::NotSent);
        }
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
    }
}
#[tokio::test]
async fn hostile_schemes_credentials_and_private_literals_fail_before_dispatch() {
    let client = SafeHttpClient::new(Limits::default(), DeploymentPolicy::default()).unwrap();
    for url in [
        "http://example.com/mcp",
        "file:///etc/passwd",
        "https://user:secret@example.com/mcp",
        "https://127.0.0.1/mcp",
        "https://[::ffff:127.0.0.1]/mcp",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/mcp",
        "https://example.com/#fragment",
    ] {
        let error = client.execute(request(url.into())).await.err().unwrap();
        assert_eq!(error.kind, K::UnsafeUrl, "{url}");
        assert_eq!(error.dispatch, D::NotSent);
    }
}
#[test]
fn addresses_cover_private_transition_and_reserved_ranges() {
    for ip in [
        "0.0.0.0",
        "10.1.2.3",
        "127.0.0.1",
        "169.254.169.254",
        "172.31.0.1",
        "192.168.1.1",
        "224.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "fe80::1",
        "fc00::1",
        "::ffff:10.0.0.1",
        "2001:db8::1",
        "2002::1",
        "64:ff9b::1",
    ] {
        assert!(!is_public_address(ip.parse().unwrap()), "{ip}");
    }
    // Shared-carrier and benchmarking ranges are not public destinations.
    for octets in [[100, 64, 0, 1], [198, 18, 0, 1]] {
        assert!(!is_public_address(IpAddr::V4(std::net::Ipv4Addr::from(
            octets
        ))));
    }
    // Build synthetic public-unicast samples, without naming live service addresses.
    assert!(is_public_address(IpAddr::V4(std::net::Ipv4Addr::new(
        11, 1, 2, 3
    ))));
    assert!(is_public_address(IpAddr::V6(std::net::Ipv6Addr::new(
        0x2600, 1, 2, 3, 0, 0, 0, 1
    ))));
}
#[test]
fn admin_private_policy_is_exact_origin_and_https_only() {
    assert!(DeploymentPolicy::allow_private_https_origins(&["http://example.com".into()]).is_err());
    assert!(
        DeploymentPolicy::allow_private_https_origins(&["https://example.com/path".into()])
            .is_err()
    );
    let policy =
        DeploymentPolicy::allow_private_https_origins(&["https://example.com:8443".into()])
            .unwrap();
    assert!(
        policy
            .private_authorities
            .contains("https://example.com:8443")
    );
    assert!(!policy.private_authorities.contains("https://example.com"));
}
#[tokio::test]
async fn a_server_that_never_answers_is_a_deadline_with_unknown_dispatch() {
    let app = Router::new().route(
        "/mcp",
        any(|| async {
            std::future::pending::<()>().await;
            ""
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = fixture_client(Limits {
        deadline: std::time::Duration::from_millis(30),
        ..Limits::default()
    });
    let error = client.execute(request(url)).await.err().unwrap();
    assert_eq!(error.kind, K::Deadline);
    assert_eq!(error.dispatch, D::MayHaveBeenSent);
    handle.abort();
}

struct RebindingResolver {
    port: u16,
    calls: AtomicUsize,
}
#[async_trait]
impl Resolver for RebindingResolver {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
        assert_eq!(host, "fixture.invalid");
        assert_eq!(port, self.port);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![SocketAddr::from((
            if call == 0 {
                [127, 0, 0, 1]
            } else {
                [169, 254, 169, 254]
            },
            port,
        ))])
    }
}
#[tokio::test]
async fn hostname_connection_is_dns_pinned_and_rebinding_never_reuses_a_connection() {
    let hits = Arc::new(AtomicUsize::new(0));
    let captured = hits.clone();
    let app = Router::new().route(
        "/mcp",
        any(move |headers: axum::http::HeaderMap| {
            let hits = captured.clone();
            async move {
                assert!(
                    headers["host"]
                        .to_str()
                        .unwrap()
                        .starts_with("fixture.invalid:")
                );
                hits.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "application/json")], "{}")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let resolver = Arc::new(RebindingResolver {
        port,
        calls: AtomicUsize::new(0),
    });
    let mut client = SafeHttpClient::with_resolver(
        Limits::default(),
        DeploymentPolicy::default(),
        resolver.clone(),
    )
    .unwrap();
    client.test_http = true;
    let url = format!("http://fixture.invalid:{port}/mcp");
    assert_eq!(
        client.execute(request(url.clone())).await.unwrap().body,
        b"{}"
    );
    // The socket accepted the pinned answer while retaining the hostname authority.
    // A second lookup changes to metadata/private space and must never dispatch.
    let error = client.execute(request(url)).await.err().unwrap();
    assert_eq!(error.kind, K::UnsafeUrl);
    assert_eq!(error.dispatch, D::NotSent);
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    handle.abort();
}

/// The non-loopback private address this machine would use to leave its network.
/// A UDP connect picks the interface without sending anything.
fn private_lan_address() -> std::net::Ipv4Addr {
    let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    socket
        .connect((std::net::Ipv4Addr::new(10, 255, 255, 255), 9))
        .expect("this test needs a network interface with a private address");
    match socket.local_addr().unwrap().ip() {
        IpAddr::V4(ip) if ip.is_private() => ip,
        other => panic!("this test needs a private address, found {other}"),
    }
}

/// Over real sockets with no test override: what a self-hosted server reaches,
/// Kyomi Cloud refuses before dispatch.
#[tokio::test]
async fn any_address_policy_reaches_loopback_and_private_servers_the_default_refuses() {
    let hits = Arc::new(AtomicUsize::new(0));
    for ip in [std::net::Ipv4Addr::LOCALHOST, private_lan_address()] {
        let captured = hits.clone();
        let app = Router::new().route(
            "/mcp",
            any(move || {
                let hits = captured.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "application/json")], "{}")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let self_hosted =
            SafeHttpClient::new(Limits::default(), DeploymentPolicy::any_address()).unwrap();
        let cloud = SafeHttpClient::new(Limits::default(), DeploymentPolicy::default()).unwrap();
        let mut urls = vec![format!("http://{ip}:{port}/mcp")];
        if ip.is_loopback() {
            urls.push(format!("http://localhost:{port}/mcp"));
        }
        for url in urls {
            let response = self_hosted.execute(request(url.clone())).await.unwrap();
            assert_eq!(response.body, b"{}", "{url}");
            for refused in [url.clone(), url.replacen("http:", "https:", 1)] {
                let error = cloud.execute(request(refused.clone())).await.err().unwrap();
                assert_eq!(error.kind, K::UnsafeUrl, "{refused}");
                assert_eq!(error.dispatch, D::NotSent, "{refused}");
            }
        }
        handle.abort();
    }
    // One request per self-hosted URL: the address, and `localhost` for loopback.
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn any_address_policy_still_refuses_redirects_and_unsafe_urls() {
    let (url, handle) = server((
        axum::http::StatusCode::FOUND,
        [("location", "https://example.com/stolen")],
        "",
    ))
    .await;
    let client = SafeHttpClient::new(Limits::default(), DeploymentPolicy::any_address()).unwrap();
    assert_eq!(
        client.execute(request(url)).await.err().unwrap().kind,
        K::Redirect
    );
    for url in [
        "file:///etc/passwd",
        "http://user:secret@127.0.0.1/mcp",
        "http://127.0.0.1/mcp#fragment",
    ] {
        let error = client.execute(request(url.into())).await.err().unwrap();
        assert_eq!(error.kind, K::UnsafeUrl, "{url}");
        assert_eq!(error.dispatch, D::NotSent);
    }
    handle.abort();
}

/// A large response arrives whole, as one JSON body and as an event stream cut
/// into small chunks with notifications in front and no end of stream.
#[tokio::test]
async fn large_responses_arrive_whole() {
    let text = "y".repeat(8 * 1024 * 1024);
    let json = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"{text}\"}}");
    let (url, handle) = server(([("content-type", "application/json")], json.clone())).await;
    let response = fixture_client(Limits::default())
        .execute(request(url))
        .await
        .unwrap();
    assert_eq!(response.body, json.as_bytes());
    handle.abort();

    let notification =
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\r\n\r\n";
    let stream = format!("{}data: {json}\r\n\r\n", notification.repeat(500));
    let expected = stream.clone();
    let app = Router::new().route(
        "/mcp",
        any(move || {
            let chunks: Vec<_> = stream
                .as_bytes()
                .chunks(1000)
                .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
                .collect();
            async move {
                (
                    [("content-type", "text/event-stream")],
                    axum::body::Body::from_stream(
                        futures_util::stream::iter(chunks).chain(futures_util::stream::pending()),
                    ),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let response = fixture_client(Limits::default())
        .execute(request(url))
        .await
        .unwrap();
    assert_eq!(response.body, expected.as_bytes());
    handle.abort();
}
