//! Loopback-only subscription latency and fallback regressions.
use sockrocket_core::{Subscription, fetch_subscription_with};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const BODY: &str = "proxies:\n  - name: fixture\n    type: ss\n    server: 192.0.2.1\n    port: 8388\n    cipher: aes-128-gcm\n    password: fixture\n";

fn sub(url: String) -> Subscription {
    Subscription {
        name: "fixture".into(),
        url,
        format: "auto".into(),
        last_updated: None,
        refresh_interval_hours: 24,
        refresh_revision: String::new(),
    }
}

async fn http(delay: Duration, status: u16) -> (String, tokio::task::JoinHandle<()>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut client, _) = server.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = client.read(&mut request).await;
        tokio::time::sleep(delay).await;
        let response = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
            BODY.len()
        );
        let _ = client.write_all(response.as_bytes()).await;
    });
    (format!("http://{addr}/private-fixture-token"), task)
}

async fn socks(
    status: u16,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    socks_responses(vec![(status, BODY)], Duration::from_millis(50)).await
}

async fn socks_responses(
    responses: Vec<(u16, &'static str)>,
    delay: Duration,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let task = tokio::spawn(async move {
        let mut handlers = tokio::task::JoinSet::new();
        loop {
            let (client, _) = server.accept().await.unwrap();
            let count = count.clone();
            let responses = responses.clone();
            handlers.spawn(async move {
                let _ = serve_socks_response(client, count, responses, delay).await;
            });
        }
    });
    (addr, requests, task)
}

async fn serve_socks_response(
    mut client: tokio::net::TcpStream,
    count: Arc<AtomicUsize>,
    responses: Vec<(u16, &'static str)>,
    delay: Duration,
) -> std::io::Result<()> {
    let mut hello = [0; 2];
    client.read_exact(&mut hello).await?;
    assert_eq!(hello[0], 5);
    let mut methods = vec![0; hello[1] as usize];
    client.read_exact(&mut methods).await?;
    client.write_all(&[5, 0]).await?;
    let mut header = [0; 4];
    client.read_exact(&mut header).await?;
    let len = match header[3] {
        1 => 4,
        3 => client.read_u8().await? as usize,
        4 => 16,
        _ => panic!("SOCKS address"),
    };
    client.read_exact(&mut vec![0; len + 2]).await?;
    client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).await?;
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(client.read_u8().await?);
        assert!(request.len() < 8192);
    }
    let index = count.fetch_add(1, Ordering::SeqCst);
    let (status, body) = responses[index.min(responses.len() - 1)];
    tokio::time::sleep(delay).await;
    let response = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(response.as_bytes()).await
}

#[tokio::test]
async fn slow_direct_path_does_not_delay_a_healthy_local_proxy() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/private-fixture-token",
        server.local_addr().unwrap()
    );
    let direct = tokio::spawn(async move {
        let (mut client, _) = server.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(client.read_u8().await.unwrap());
            assert!(request.len() < 8192);
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), client.read(&mut [0]))
                .await
                .expect("losing direct request was not cancelled")
                .unwrap(),
            0
        );
    });
    let (proxy, requests, proxy_task) = socks(200).await;
    let started = Instant::now();
    let nodes = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_subscription_with(&sub(url), Some(proxy)),
    )
    .await
    .expect("a working proxy waited for the slow direct path")
    .unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    eprintln!(
        "slow-direct healthy-proxy elapsed_ms={}",
        started.elapsed().as_millis()
    );
    direct.await.unwrap();
    proxy_task.abort();
}

#[tokio::test]
async fn a_fast_valid_route_wins_without_waiting_for_the_other_route() {
    let (url, direct) = http(Duration::ZERO, 200).await;
    let (proxy, requests, proxy_task) = socks(200).await;
    assert_eq!(
        fetch_subscription_with(&sub(url), Some(proxy))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    direct.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn direct_http_errors_allow_a_successful_proxy_download() {
    let (url, direct) = http(Duration::ZERO, 403).await;
    let (proxy, requests, proxy_task) = socks(200).await;
    let nodes = fetch_subscription_with(&sub(url), Some(proxy))
        .await
        .unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    direct.await.unwrap();
    proxy_task.abort();
}

#[tokio::test]
async fn proxy_failure_does_not_abort_a_direct_download_that_can_finish() {
    let (url, direct) = http(Duration::from_millis(900), 200).await;
    let (proxy, requests, proxy_task) = socks(403).await;
    assert_eq!(
        fetch_subscription_with(&sub(url), Some(proxy))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    direct.await.unwrap();
    proxy_task.abort();
}

async fn http_responses(
    responses: Vec<(u16, &'static str)>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    http_fixture(move |index, _| responses[index.min(responses.len() - 1)]).await
}

async fn http_fixture(
    reply: impl Fn(usize, &str) -> (u16, &'static str) + Send + 'static,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while let Ok(byte) = client.read_u8().await {
                request.push(byte);
                if request.ends_with(b"\r\n\r\n") || request.len() >= 8192 {
                    break;
                }
            }
            if !request.ends_with(b"\r\n\r\n") {
                continue;
            }
            let index = requests.fetch_add(1, Ordering::SeqCst);
            let (status, body) = reply(index, &String::from_utf8_lossy(&request));
            let response = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = client.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}/private-fixture-token"), count, task)
}

fn user_agent(request: &str) -> &str {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.trim())
        .unwrap_or_default()
}

#[tokio::test]
async fn subscription_requests_negotiate_only_clash_sources() {
    for (format, query, agent) in [
        ("clash", "", "clash.meta"),
        ("auto", "?foo=1&clash=1", "clash.meta"),
        ("auto", "?clash=0", "Sockrocket/0.1"),
        ("auto", "?hint=clash%3D1", "Sockrocket/0.1"),
    ] {
        let unexpected = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&unexpected);
        let (url, _, task) = http_fixture(move |_, request| {
            if user_agent(request) != agent {
                count.fetch_add(1, Ordering::SeqCst);
            }
            (200, BODY)
        })
        .await;
        let mut source = sub(format!("{url}{query}"));
        source.format = format.into();
        let nodes = fetch_subscription_with(&source, None).await.unwrap();
        assert_eq!(nodes[0].name, "fixture");
        assert_eq!(unexpected.load(Ordering::SeqCst), 0, "{format} {query}");
        task.abort();
    }
}

#[tokio::test]
async fn clash_subscriptions_retry_the_original_agent_for_incompatible_representations() {
    for response in [(200, "<html>unknown client</html>"), (406, "")] {
        let seen_clash = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&seen_clash);
        let (url, _, task) = http_fixture(move |_, request| match user_agent(request) {
            "clash.meta" => {
                count.fetch_add(1, Ordering::SeqCst);
                response
            }
            "Sockrocket/0.1" => (200, BODY),
            _ => (400, ""),
        })
        .await;
        let nodes = fetch_subscription_with(&sub(format!("{url}?clash=1")), None)
            .await
            .unwrap();
        assert_eq!(nodes[0].name, "fixture");
        assert!(seen_clash.load(Ordering::SeqCst) > 0);
        task.abort();
    }
}

#[tokio::test]
async fn original_agent_retries_transient_errors_after_clash_is_rejected() {
    for recover in [true, false] {
        let fallback_count = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::clone(&fallback_count);
        let (url, total, task) = http_fixture(move |_, request| match user_agent(request) {
            "clash.meta" => (406, ""),
            "Sockrocket/0.1" => {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if recover && attempt >= 3 {
                    (200, BODY)
                } else {
                    (503, "")
                }
            }
            _ => panic!("unexpected subscription user agent"),
        })
        .await;

        let result = fetch_subscription_with(&sub(format!("{url}?clash=1")), None).await;
        let fallback = fallback_count.load(Ordering::SeqCst);
        let primary = total.load(Ordering::SeqCst) - fallback;
        assert_eq!(primary, 1);
        if recover {
            assert_eq!(result.unwrap()[0].name, "fixture");
            assert_eq!(fallback, 4);
        } else {
            assert!(result.unwrap_err().to_string().contains("406"));
            assert_eq!(fallback, 4);
        }
        task.abort();
    }
}

#[tokio::test]
async fn a_direct_http_200_block_page_does_not_beat_a_valid_proxy_subscription() {
    let (url, count, direct) = http_responses(vec![(200, "<html>Access denied</html>")]).await;
    let (proxy, requests, proxy_task) = socks(200).await;
    let nodes = fetch_subscription_with(&sub(url), Some(proxy))
        .await
        .unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    direct.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn a_direct_subscription_can_succeed_on_the_third_retry() {
    let (url, requests, direct) =
        http_responses([vec![(503, ""); 3], vec![(200, BODY)]].concat()).await;
    let nodes = fetch_subscription_with(&sub(url), None).await.unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    direct.abort();
}

#[tokio::test]
async fn a_proxy_subscription_can_succeed_on_the_third_retry_while_direct_fails() {
    let (url, direct_requests, direct) = http_responses(vec![(403, "")]).await;
    let (proxy, requests, proxy_task) = socks_responses(
        [vec![(503, ""); 3], vec![(200, BODY)]].concat(),
        Duration::from_millis(20),
    )
    .await;
    let nodes = fetch_subscription_with(&sub(url), Some(proxy))
        .await
        .unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    assert_eq!(direct_requests.load(Ordering::SeqCst), 1);
    direct.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn only_transient_http_failures_retry_and_errors_stay_private() {
    let (url, direct_requests, direct) = http_responses(vec![(403, "")]).await;
    let (proxy, requests, proxy_task) = socks(503).await;
    let error = fetch_subscription_with(&sub(url), Some(proxy))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("403"));
    assert!(!format!("{error:#}").contains("private-fixture-token"));
    assert_eq!(direct_requests.load(Ordering::SeqCst), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    direct.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn permanent_statuses_never_retry_or_start_a_standby_request() {
    for status in [400, 401, 404, 410, 422, 501] {
        let (url, requests, direct) = http_responses(vec![(status, "")]).await;
        let (proxy, proxy_requests, proxy_task) = socks(200).await;
        let error = fetch_subscription_with(&sub(url), Some(proxy))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(&status.to_string()));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(proxy_requests.load(Ordering::SeqCst), 0);
        direct.abort();
        proxy_task.abort();
    }
}

#[tokio::test]
async fn partial_responses_are_rejected_even_with_a_valid_node() {
    for status in [
        "206 Partial Content",
        "200 OK\r\nContent-Range: bytes 0-3/100",
    ] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut client, _) = server.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = client.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                BODY.len()
            );
            client.write_all(response.as_bytes()).await.unwrap();
        });
        let error = fetch_subscription_with(&sub(format!("http://{addr}/?clash=1")), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("partial content"));
        task.await.unwrap();
    }
}

#[tokio::test]
async fn rate_limited_direct_download_does_not_trigger_a_socks_duplicate() {
    for seconds in [1, 120] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut client, _) = server.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = client.read(&mut request).await;
            let start = Instant::now();
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {seconds}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            client.write_all(response.as_bytes()).await.unwrap();
            if seconds == 1 {
                let (mut client, _) = server.accept().await.unwrap();
                let _ = client.read(&mut request).await;
                assert!(start.elapsed() >= Duration::from_secs(1));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                    BODY.len()
                );
                client.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let (proxy, requests, proxy_task) = socks(200).await;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_subscription_with(&sub(format!("http://{addr}/?clash=1")), Some(proxy)),
        )
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        if seconds == 1 {
            assert_eq!(result.unwrap().len(), 1);
        } else {
            assert!(result.unwrap_err().to_string().contains("429"));
        }
        task.await.unwrap();
        proxy_task.abort();
    }
}
