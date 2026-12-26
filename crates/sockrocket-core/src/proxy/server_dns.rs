//! Resolve subscription endpoints before constructing transports, retaining TLS identity.
use super::{
    connector::{BoxProxyStream, Outbound, SharedOutbound},
    datagram::{BoxDatagram, DatagramFuture},
};
use crate::{
    config::{
        model::*,
        server_dns::{KEY, ServerDns},
    },
    dns::DnsResolver,
};
use anyhow::Result;
use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
};

pub(super) async fn endpoint_addresses(resolver: &DnsResolver, host: &str) -> Result<Vec<IpAddr>> {
    let mut ips = resolver
        .resolve_addresses(host)
        .await
        .map_err(|_| anyhow::anyhow!("Subscription proxy server DNS lookup failed"))?;
    anyhow::ensure!(
        !ips.is_empty(),
        "Subscription proxy server DNS returned no address"
    );
    if ips.len() > 1 {
        let mut seen = std::collections::HashSet::new();
        ips.retain(|ip| seen.insert(*ip));
    }
    Ok(ips)
}

#[derive(Default)]
struct EndpointCache {
    // Reuse in-progress sessions without allowing a failed attempt to change
    // address preference or keeping losing connection pools alive.
    candidates: Vec<(IpAddr, Weak<dyn Outbound>)>,
    winner: Option<(IpAddr, SharedOutbound)>,
}

pub struct ServerDnsOutbound {
    node: Node,
    resolver: DnsResolver,
    warm: bool,
    cached: Mutex<EndpointCache>,
}
impl ServerDnsOutbound {
    pub fn new(node: &Node, policy: ServerDns, warm: bool) -> Result<Self> {
        let resolver = DnsResolver::with_config(policy.config()?);
        let mut node = node.clone();
        node.extra.remove(KEY);
        // Validate protocol/security options now, before the first request.
        super::factory::create_outbound_unwarmed(&node)?;
        Ok(Self {
            node,
            resolver,
            warm,
            cached: Mutex::default(),
        })
    }
    fn candidates(&self, mut ips: Vec<IpAddr>) -> Vec<SocketAddr> {
        let mut cache = self.cached.lock().unwrap();
        if let Some((ip, _)) = &cache.winner {
            if let Some(index) = ips.iter().position(|candidate| candidate == ip) {
                ips[..=index].rotate_right(1);
            } else {
                cache.winner = None;
            }
        }
        drop(cache);
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, self.node.port))
            .collect()
    }

    fn outbound(&self, ip: IpAddr) -> Result<SharedOutbound> {
        let mut cached = self.cached.lock().unwrap();
        cached
            .candidates
            .retain(|(_, weak)| weak.strong_count() != 0);
        if let Some(outbound) = cached
            .candidates
            .iter()
            .find(|(candidate, _)| *candidate == ip)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return Ok(SharedOutbound(outbound));
        }
        let mut node = self.node.clone();
        node.server = ip.to_string();
        preserve_identity(&mut node, &self.node);
        let outbound = if self.warm {
            super::factory::create_outbound(&node)?
        } else {
            super::factory::create_outbound_unwarmed(&node)?
        };
        cached.candidates.push((ip, Arc::downgrade(&outbound.0)));
        Ok(outbound)
    }

    async fn connect_candidates<T, F>(
        &self,
        ips: Vec<IpAddr>,
        connect: impl Fn(SharedOutbound) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let candidates = self.candidates(ips);
        let (ip, outbound, value) = super::transport::race_addresses(&candidates, |addr| {
            let connect = &connect;
            async move {
                let ip = addr.ip();
                let outbound = self.outbound(ip)?;
                let result = connect(outbound.clone()).await?;
                Ok::<_, anyhow::Error>((ip, outbound, result))
            }
        })
        .await?;
        self.cached.lock().unwrap().winner = Some((ip, outbound));
        Ok(value)
    }
}
fn preserve_identity(node: &mut Node, original: &Node) {
    let implicit_tls = matches!(
        node.protocol,
        ProxyProtocol::AnyTls { .. }
            | ProxyProtocol::Tuic { .. }
            | ProxyProtocol::Hysteria2 { .. }
            | ProxyProtocol::Trojan { .. }
    );
    if node.transport.is_none() && implicit_tls {
        node.transport = Some(
            serde_json::from_value(serde_json::json!({"type":"tls"})).expect("static transport"),
        );
    }
    if let Some(t) = node.transport.as_mut() {
        if t.tls.is_none()
            && (implicit_tls || t.transport_type == TransportType::Tls)
            && t.reality.is_none()
        {
            t.tls = Some(TlsConfig {
                sni: None,
                skip_cert_verify: false,
                alpn: None,
                fingerprint: None,
            });
        }
        if let Some(tls) = t.tls.as_mut() {
            tls.sni.get_or_insert_with(|| original.server.clone());
        }
        if let Some(r) = t.reality.as_mut() {
            r.sni.get_or_insert_with(|| original.server.clone());
        }
        if matches!(
            t.transport_type,
            TransportType::WebSocket | TransportType::HttpUpgrade
        ) {
            // Both upgrade transports default Host to the configured server name.
            let ws = t.ws.get_or_insert(WsConfig {
                path: None,
                host: None,
                headers: None,
            });
            if ws.effective_host().is_none() {
                ws.host = Some(original.server.clone());
            }
        }
    }
}
impl Outbound for ServerDnsOutbound {
    fn connect(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<BoxProxyStream>> + Send + '_>> {
        let host = host.to_owned();
        Box::pin(async move {
            let ips = endpoint_addresses(&self.resolver, &self.node.server).await?;
            let host = host.as_str();
            self.connect_candidates(
                ips,
                |outbound| async move { outbound.connect(host, port).await },
            )
            .await
        })
    }
    fn connect_datagram(&self, host: &str, port: u16) -> DatagramFuture<'_, BoxDatagram> {
        let host = host.to_owned();
        Box::pin(async move {
            let ips = endpoint_addresses(&self.resolver, &self.node.server).await?;
            let host = host.as_str();
            self.connect_candidates(ips, |outbound| async move {
                outbound.0.connect_datagram(host, port).await
            })
            .await
        })
    }
    fn name(&self) -> &str {
        self.node.protocol.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::{DnsConfig, DnsServer};
    use tokio::net::{TcpListener, UdpSocket};
    fn node() -> Node {
        crate::config::clash::parse_clash_config("proxies:\n- {name: synthetic, type: ss, server: endpoint.example.test, port: 443, cipher: aes-128-gcm, password: synthetic}\n").unwrap().remove(0)
    }
    fn wrapper() -> ServerDnsOutbound {
        ServerDnsOutbound::new(
            &node(),
            ServerDns {
                servers: vec!["1.1.1.1".into()],
                bootstrap: vec![],
                insecure_servers: vec![],
                ipv6: false,
            },
            false,
        )
        .unwrap()
    }
    #[test]
    fn preserves_implicit_and_explicit_tls_identity_and_reuses_transport() {
        let mut n = node();
        n.protocol = ProxyProtocol::AnyTls {
            pool: Default::default(),
            password: "synthetic".into(),
            udp: true,
        };
        let mut resolved = n.clone();
        resolved.server = "192.0.2.1".into();
        preserve_identity(&mut resolved, &n);
        assert_eq!(
            resolved
                .transport
                .as_ref()
                .unwrap()
                .tls
                .as_ref()
                .unwrap()
                .sni
                .as_deref(),
            Some("endpoint.example.test")
        );
        resolved
            .transport
            .as_mut()
            .unwrap()
            .tls
            .as_mut()
            .unwrap()
            .sni = Some("explicit.example.test".into());
        preserve_identity(&mut resolved, &n);
        assert_eq!(
            resolved.transport.unwrap().tls.unwrap().sni.as_deref(),
            Some("explicit.example.test")
        );
        let w = wrapper();
        let a = w.outbound("192.0.2.1".parse().unwrap()).unwrap();
        let b = w.outbound("192.0.2.1".parse().unwrap()).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a.0, &b.0));
    }
    #[tokio::test(start_paused = true)]
    async fn stalled_endpoint_yields_to_a_reusable_winner_until_dns_changes() {
        use tokio::time::{Duration, Instant};
        let w = wrapper();
        let a = IpAddr::from([192, 0, 2, 1]);
        let b = IpAddr::from([192, 0, 2, 2]);
        let slow = w.outbound(a).unwrap();
        let start = Instant::now();
        let selected = w
            .connect_candidates(vec![a, b], |out| {
                let stalled = Arc::ptr_eq(&out.0, &slow.0);
                async move {
                    if stalled {
                        std::future::pending::<()>().await;
                    }
                    Ok(out)
                }
            })
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        assert_eq!(Arc::strong_count(&slow.0), 1, "losing dial was not dropped");
        let winner = Arc::downgrade(&selected.0);
        drop(selected);
        let next = Instant::now();
        let reused = w
            .connect_candidates(vec![a, b], |out| std::future::ready(Ok(out)))
            .await
            .unwrap();
        assert_eq!(next.elapsed(), Duration::ZERO);
        assert!(Arc::ptr_eq(&reused.0, &winner.upgrade().unwrap()));
        drop(reused);
        assert_eq!(w.candidates(vec![a])[0].ip(), a);
        assert!(winner.upgrade().is_none(), "stale endpoint kept alive");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_or_cancelled_endpoints_are_not_promoted() {
        use tokio::time::{Duration, Instant, timeout};
        let w = wrapper();
        let ips = vec![IpAddr::from([192, 0, 2, 1]), IpAddr::from([192, 0, 2, 2])];
        let start = Instant::now();
        let attempts = std::cell::Cell::new(0);
        let result = w
            .connect_candidates(ips.clone(), |_| {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err::<(), _>(anyhow::anyhow!("unreachable")))
            })
            .await;
        assert!(result.is_err());
        assert_eq!(attempts.get(), 2);
        assert_eq!(start.elapsed(), Duration::ZERO);
        let pending = w.connect_candidates(ips, |out| async move {
            std::future::pending::<()>().await;
            Ok(out)
        });
        assert!(timeout(Duration::from_millis(400), pending).await.is_err());
        let cache = w.cached.lock().unwrap();
        assert!(cache.winner.is_none());
        assert!(
            cache
                .candidates
                .iter()
                .all(|(_, weak)| weak.upgrade().is_none())
        );
    }

    #[tokio::test]
    async fn resolved_upgrade_transports_preserve_the_wire_host_and_path() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        for network in ["ws", "httpupgrade"] {
            for (options, expected_host, expected_path) in [
                ("", "endpoint.example.test", "/"),
                (", ws-opts: {path: /path}", "endpoint.example.test", "/path"),
                (
                    ", ws-opts: {path: /path, headers: {Host: cdn.example.test:8443}}",
                    "cdn.example.test:8443",
                    "/path",
                ),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let yaml = format!(
                    "dns: {{enable: true, nameserver: [192.0.2.53]}}\nproxies:\n- {{name: ws-test, type: vmess, server: endpoint.example.test, port: {}, uuid: 00000000-0000-0000-0000-000000000001, network: {network}{options}}}",
                    addr.port()
                );
                let node = crate::config::clash::parse_clash_config(&yaml)
                    .unwrap()
                    .remove(0);
                let policy = ServerDns::from_node(&node).unwrap().unwrap();
                let wrapper = ServerDnsOutbound::new(&node, policy, false).unwrap();
                let resolved = wrapper.outbound(addr.ip()).unwrap();
                let capture = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut lines = BufReader::new(stream).lines();
                    assert_eq!(
                        lines.next_line().await.unwrap().unwrap(),
                        format!("GET {expected_path} HTTP/1.1")
                    );
                    let mut host = None;
                    while let Some(line) = lines.next_line().await.unwrap() {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("host")
                        {
                            host = Some(value.trim().to_owned());
                        }
                    }
                    assert_eq!(host.as_deref(), Some(expected_host), "{network}{options}");
                };
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    tokio::select! {
                        () = capture => {}
                        result = resolved.connect("destination.example.test", 80) =>
                            panic!("outbound finished before {network} handshake: {:?}", result.err()),
                    }
                })
                .await
                .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn subscription_dns_controls_actual_socket_and_never_falls_back() {
        let dns = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = dns.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0; 4096];
            loop {
                let (len, peer) = dns.recv_from(&mut buf).await.unwrap();
                let reply =
                    crate::dns::build_dns_response(&buf[..len], &["127.0.0.1".parse().unwrap()])
                        .unwrap();
                dns.send_to(&reply, peer).await.unwrap();
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut w = wrapper();
        w.node.port = listener.local_addr().unwrap().port();
        w.resolver = DnsResolver::with_config(DnsConfig {
            servers: vec![DnsServer::Udp(server)],
            fallback: vec![],
            ..Default::default()
        });
        let _stream = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            w.connect("target.example.test", 80),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let latency = super::super::speedtest::probe_tcp_endpoint(
            &w.node.server,
            w.node.port,
            Some(&w.resolver),
            2,
        )
        .await
        .unwrap();
        assert!(latency <= 2000);
        tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        task.abort();
        w.resolver = DnsResolver::with_config(DnsConfig {
            servers: vec![],
            fallback: vec![],
            ..Default::default()
        });
        assert!(
            w.connect("target.example.test", 80)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("DNS")
        );
        assert!(
            super::super::speedtest::probe_tcp_endpoint(
                &w.node.server,
                w.node.port,
                Some(&w.resolver),
                2
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("DNS")
        );
    }
}
