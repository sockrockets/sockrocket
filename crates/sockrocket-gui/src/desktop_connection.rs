//! Desktop listener endpoints, reachability checks and ordering for OS proxy changes.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use anyhow::{Result, ensure};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listeners {
    pub bind: IpAddr,
    pub socks_port: u16,
    pub http_port: u16,
}

impl Listeners {
    pub fn new(host: &str, socks_port: u16, http_port: u16) -> Result<Self> {
        ensure!(
            socks_port != 0 && http_port != 0,
            "Ports must be between 1 and 65535"
        );
        ensure!(
            socks_port != http_port,
            "HTTP and SOCKS5 must use different ports"
        );
        let host = host.trim();
        let bind = if host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            IpAddr::V6(
                inner
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid IPv6 address"))?,
            )
        } else {
            host.parse()
                .map_err(|_| anyhow::anyhow!("Enter an IPv4 or IPv6 address, or localhost"))?
        };
        ensure!(
            !bind.is_multicast() && bind != Ipv4Addr::BROADCAST,
            "Invalid listener address"
        );
        Ok(Self {
            bind,
            socks_port,
            http_port,
        })
    }

    /// Wildcards belong on the listening socket, never in a client or an OS proxy setting.
    pub fn client_ip(self) -> IpAddr {
        match self.bind {
            IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
            ip => ip,
        }
    }

    pub fn http(self) -> SocketAddr {
        SocketAddr::new(self.client_ip(), self.http_port)
    }

    pub fn socks(self) -> SocketAddr {
        SocketAddr::new(self.client_ip(), self.socks_port)
    }
}

// The OS can display a permission prompt or wait for a settings daemon. Keep
// those calls off the rendering thread. A later disconnect supersedes queued
// enables, even if the worker pool starts them in the opposite order.
#[derive(Default)]
pub struct ProxyChanges {
    latest: AtomicU64,
    closed: AtomicBool,
    worker: Mutex<()>,
}

impl ProxyChanges {
    pub fn request(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    }

    pub fn current(&self, request: u64) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.latest.load(Ordering::SeqCst) == request
    }

    pub fn run<T>(&self, request: u64, f: impl FnOnce() -> T) -> Option<T> {
        let _lock = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        self.current(request).then(f)
    }

    /// Drain an in-progress write before the final ownership-aware restore.
    pub fn finish(&self) {
        self.closed.store(true, Ordering::SeqCst);
        drop(self.worker.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

pub async fn verify(endpoint: SocketAddr, direct: bool) -> Result<String> {
    if direct {
        tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(endpoint)).await??;
        return Ok("Direct relay responding".into());
    }
    for seconds in [5, 8] {
        if seconds == 8 {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        // Stop on first success. Dropping the set also cancels slow probes
        // when a different node is selected or a session terminates.
        let mut attempts = tokio::task::JoinSet::new();
        for host in ["www.gstatic.com", "cp.cloudflare.com", "dns.google"] {
            attempts.spawn(async move {
                tokio::time::timeout(Duration::from_secs(seconds), probe(endpoint, host)).await??;
                Ok::<_, anyhow::Error>(host)
            });
        }
        if let Some(host) = first_success(attempts).await {
            return Ok(format!("CONNECT {host}"));
        }
    }
    anyhow::bail!("Proxy check failed. Retry or choose another node.")
}

async fn first_success(
    mut attempts: tokio::task::JoinSet<Result<&'static str>>,
) -> Option<&'static str> {
    while let Some(result) = attempts.join_next().await {
        if let Ok(Ok(host)) = result {
            return Some(host);
        }
    }
    None
}

async fn probe(endpoint: SocketAddr, host: &str) -> Result<()> {
    check_connect(TcpStream::connect(endpoint).await?, host).await
}

async fn check_connect(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    host: &str,
) -> Result<()> {
    let request = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    // A TCP read may contain only part of the status line.
    let mut line = String::new();
    BufReader::new(stream)
        .take(4096)
        .read_line(&mut line)
        .await?;
    let mut fields = line.split_ascii_whitespace();
    ensure!(
        line.ends_with('\n')
            && matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1"))
            && fields.next() == Some("200"),
        "HTTP tunnel was not established"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_endpoints_follow_the_bound_address_family() {
        for (host, expected) in [
            ("0.0.0.0", "127.0.0.1:1087"),
            ("localhost", "127.0.0.1:1087"),
            ("[::]", "[::1]:1087"),
            ("::1", "[::1]:1087"),
            ("192.0.2.4", "192.0.2.4:1087"),
        ] {
            let listeners = Listeners::new(host, 1080, 1087).unwrap();
            assert_eq!(listeners.http().to_string(), expected);
            assert_eq!(listeners.socks().ip(), listeners.http().ip());
            assert_eq!(listeners.socks().port(), 1080);
        }
        for host in ["", "127.0.0.1:8080", "[::1", "224.0.0.1", "255.255.255.255"] {
            assert!(Listeners::new(host, 1080, 1087).is_err());
        }
        for (a, b) in [(0, 8080), (1080, 0), (8080, 8080)] {
            assert!(Listeners::new("::1", a, b).is_err());
        }
    }

    #[test]
    fn cancelled_and_shutdown_requests_cannot_write() {
        let changes = ProxyChanges::default();
        let enable = changes.request();
        let disable = changes.request();
        assert_eq!(changes.run(disable, || 1), Some(1));
        assert!(changes.run(enable, || panic!()).is_none());
        changes.finish();
        assert!(changes.run(changes.request(), || panic!()).is_none());
    }

    #[test]
    fn existing_desktop_config_keeps_defaults_and_opt_out_round_trips() {
        let mut config = sockrocket_core::AppConfig::default();
        let old = serde_yaml::to_string(&config).unwrap();
        assert!(!old.contains("auto_system_proxy"));
        assert!(!old.contains("resume_on_launch"));
        config = sockrocket_core::AppConfig::from_yaml_str(&old).unwrap();
        assert!(config.auto_system_proxy && config.resume_on_launch);
        config.auto_system_proxy = false;
        config.resume_on_launch = false;
        let saved = serde_yaml::to_string(&config).unwrap();
        let back = sockrocket_core::AppConfig::from_yaml_str(&saved).unwrap();
        assert!(!back.auto_system_proxy && !back.resume_on_launch);
    }

    #[tokio::test]
    async fn fragmented_success_wins_without_waiting_for_stalled_connections() {
        let (mut server, client) = tokio::io::duplex(256);
        let mut attempts = tokio::task::JoinSet::new();
        attempts.spawn(std::future::pending());
        attempts.spawn(async {
            check_connect(client, "example.invalid").await?;
            Ok("example.invalid")
        });
        tokio::spawn(async move {
            let mut buf = [0; 128];
            let n = server.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"CONNECT example.invalid:443 "));
            server.write_all(b"HTTP/1.1 2").await.unwrap();
            tokio::task::yield_now().await;
            server
                .write_all(b"00 Connection Established\r\n\r\n")
                .await
                .unwrap();
        });
        let result = tokio::time::timeout(Duration::from_secs(2), first_success(attempts))
            .await
            .unwrap();
        assert_eq!(result, Some("example.invalid"));
    }

    #[tokio::test]
    async fn incomplete_or_rejected_connect_does_not_verify() {
        for response in [
            "HTTP/1.1 200",
            "HTTP/1.1 502 Bad Gateway\r\n",
            "HTTP/1.1 2000\r\n",
        ] {
            let (mut server, client) = tokio::io::duplex(256);
            server.write_all(response.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
            assert!(check_connect(client, "example.invalid").await.is_err());
        }
    }
}
