use std::sync::Arc;

use anyhow::Result;

use crate::config::model::{Node, ProxyProtocol};
use crate::config::server_dns::ServerDns;
use crate::dns::DnsResolver;

use super::connector::{Outbound, SharedOutbound};
use super::hysteria2::Hysteria2Outbound;
use super::shadow_tls::ShadowTlsOutbound;
use super::ss::{SsOutbound, normalize_ss_cipher};
use super::trojan::TrojanOutbound;
use super::tuic::TuicOutbound;
use super::vless::VlessOutbound;
use super::vmess::VMessOutbound;

/// Number of retry attempts for transient connection failures (TCP-based protocols).
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;

/// Create an outbound connector from a Node configuration.
///
/// TCP-based outbounds (VLess, VMess, Trojan, Shadowsocks) are wrapped with
/// retry logic to handle transient network blips that self-resolve quickly.
///
/// QUIC-based outbounds (TUIC, Hysteria2) are NOT wrapped with outer retry:
/// they maintain a persistent connection internally via `get_connection()`,
/// which already handles reconnection. Adding outer retry would only multiply
/// the already-long QUIC handshake timeout on truly unreachable servers.
pub fn create_outbound(node: &Node) -> Result<SharedOutbound> {
    create_outbound_inner(node, true)
}

/// Create an outbound for one-shot probe/latency use.
///
/// Identical to [`create_outbound`] except pool-carrying outbounds (VLESS,
/// VMess, Trojan, Shadowsocks+shadow-tls) are built without background pool
/// warm-up: a single latency probe would otherwise fire up to a full pool of
/// TCP+TLS pre-connect handshakes at every candidate server.
pub fn create_outbound_unwarmed(node: &Node) -> Result<SharedOutbound> {
    create_outbound_inner(node, false)
}

fn create_outbound_inner(node: &Node, warm_pool: bool) -> Result<SharedOutbound> {
    let policy = ServerDns::from_node(node)?.filter(|_| {
        node.server
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_err()
    });
    // HY2 resolves at session creation. Keep the original hostname on the
    // transport so a verified QUIC session survives a rotating DNS answer.
    let outbound = match policy {
        Some(policy) if !matches!(node.protocol, ProxyProtocol::Hysteria2 { .. }) => {
            SharedOutbound(Arc::new(super::server_dns::ServerDnsOutbound::new(
                node, policy, warm_pool,
            )?))
        }
        policy => build_outbound_inner(node, warm_pool, policy)?,
    };
    apply_traffic_policy(node, outbound)
}

fn apply_traffic_policy(node: &Node, outbound: SharedOutbound) -> Result<SharedOutbound> {
    if node
        .extra
        .get(crate::config::v2ray::UDP_ONLY)
        .is_some_and(|v| v == "true")
    {
        anyhow::ensure!(
            node.protocol.supports_udp(),
            "UDP-only node has UDP disabled"
        );
        Ok(SharedOutbound(Arc::new(
            super::connector::DatagramOnlyOutbound(outbound),
        )))
    } else if node.protocol.supports_udp() {
        Ok(outbound)
    } else {
        Ok(SharedOutbound(Arc::new(
            super::connector::StreamOnlyOutbound(outbound),
        )))
    }
}

fn build_outbound_inner(
    node: &Node,
    warm_pool: bool,
    policy: Option<ServerDns>,
) -> Result<SharedOutbound> {
    anyhow::ensure!(
        !node
            .transport
            .as_ref()
            .is_some_and(|t| t.transport_type == crate::config::model::TransportType::Xhttp)
            || matches!(node.protocol, ProxyProtocol::VLess { .. }),
        "XHTTP is currently supported only for VLESS"
    );
    let ech = crate::config::ech::EchSource::from_node(node)?;
    match &node.protocol {
        ProxyProtocol::Mieru { username, password } => {
            anyhow::ensure!(
                node.transport.is_none(),
                "Mieru uses its native TCP transport"
            );
            crate::config::model::validate_mieru_endpoint(
                &node.server,
                node.port,
                username,
                password,
            )?;
            Ok(SharedOutbound(Arc::new(super::mieru::Mieru::new(
                node, username, password,
            ))))
        }
        ProxyProtocol::Wireguard { config } => {
            anyhow::ensure!(
                node.transport.is_none(),
                "WireGuard does not use a separate stream transport"
            );
            Ok(SharedOutbound(Arc::new(
                super::wireguard::WireguardOutbound::new(&node.server, node.port, config)?,
            )))
        }
        ProxyProtocol::AnyTls { password, pool, .. } => {
            if let Some(t) = &node.transport {
                anyhow::ensure!(
                    matches!(
                        t.transport_type,
                        crate::config::model::TransportType::Tcp
                            | crate::config::model::TransportType::Tls
                    ) && t.ws.is_none()
                        && t.reality.is_none(),
                    "AnyTLS requires its native TLS transport"
                );
            }
            Ok(SharedOutbound(Arc::new(
                super::anytls::AnyTlsOutbound::new_pinned(
                    &node.server,
                    node.port,
                    password,
                    node.transport.as_ref().and_then(|t| t.tls.as_ref()),
                    warm_pool,
                    pool,
                    (
                        ech,
                        node.extra
                            .get(crate::config::v2ray::TLS_CERT_PIN)
                            .map(|p| crate::config::v2ray::parse_tuic_certificate_pin(p))
                            .transpose()?,
                    ),
                )?,
            )))
        }
        ProxyProtocol::VLess { uuid, flow, .. } => {
            let encoding = super::vless::PacketEncoding::parse(
                node.extra
                    .get(super::vless::PACKET_ENCODING)
                    .map(String::as_str),
                flow.as_deref(),
            )?;
            let mut out = match flow.as_deref().filter(|value| !value.is_empty()) {
                Some(super::vision::FLOW) => VlessOutbound::new_vision(
                    &node.server,
                    node.port,
                    uuid,
                    node.transport.as_ref(),
                    warm_pool,
                    ech,
                )?,
                Some(_) => anyhow::bail!("Unsupported VLESS flow"),
                None => VlessOutbound::build(
                    &node.server,
                    node.port,
                    uuid,
                    node.transport.as_ref(),
                    warm_pool,
                    ech,
                )?,
            };
            out.packet_encoding = encoding;
            if let Some(value) = node.extra.get(crate::config::v2ray::VLESS_ENCRYPTION) {
                out.encryption = super::vless::encryption::parse_client_encryption(value)
                    .map_err(anyhow::Error::msg)?;
                anyhow::ensure!(
                    out.encryption.is_none() || flow.as_deref().unwrap_or("").is_empty(),
                    "VLESS Encryption with Vision direct copy is not supported"
                );
            }
            Ok(SharedOutbound(Arc::new(out)).with_retry(DEFAULT_RETRY_ATTEMPTS))
        }

        ProxyProtocol::Trojan { password, .. } => {
            let out = TrojanOutbound::build(
                &node.server,
                node.port,
                password,
                node.transport.as_ref(),
                warm_pool,
                ech,
            );
            Ok(SharedOutbound(Arc::new(out)).with_retry(DEFAULT_RETRY_ATTEMPTS))
        }

        ProxyProtocol::Shadowsocks {
            cipher,
            password,
            shadow_tls,
            udp,
        } => {
            anyhow::ensure!(
                node.transport.as_ref().is_none_or(|t| {
                    t.transport_type == crate::config::model::TransportType::Tcp
                        && t.tls.is_none()
                        && t.reality.is_none()
                        && t.ws.is_none()
                        && t.grpc.is_none()
                        && t.xhttp.is_none()
                }),
                "SS requires a plugin for outer transports"
            );
            let uot = crate::config::ss_plugin::uot_version(&node.extra)?;
            anyhow::ensure!(
                uot.is_none() || shadow_tls.is_none(),
                "ShadowTLS only supports TCP"
            );
            let normalized_cipher = normalize_ss_cipher(cipher);
            let out = match shadow_tls {
                Some(st) => {
                    let st_out = if warm_pool {
                        ShadowTlsOutbound::new(
                            &node.server,
                            node.port,
                            normalized_cipher,
                            password,
                            &st.host,
                            &st.password,
                            st.skip_cert_verify,
                        )?
                    } else {
                        ShadowTlsOutbound::new_unwarmed(
                            &node.server,
                            node.port,
                            normalized_cipher,
                            password,
                            &st.host,
                            &st.password,
                            st.skip_cert_verify,
                        )?
                    };
                    Arc::new(st_out) as Arc<dyn Outbound>
                }
                None => {
                    let mut out =
                        SsOutbound::new(&node.server, node.port, normalized_cipher, password)?
                            .with_udp(*udp);
                    out.uot_version = uot;
                    out.plugin = crate::config::ss_plugin::Plugin::load(&node.extra)?;
                    Arc::new(out) as Arc<dyn Outbound>
                }
            };
            Ok(SharedOutbound(out).with_retry(DEFAULT_RETRY_ATTEMPTS))
        }

        ProxyProtocol::VMess {
            uuid,
            cipher,
            alter_id,
            ..
        } => {
            let mut out = VMessOutbound::build(
                &node.server,
                node.port,
                uuid,
                cipher,
                node.transport.as_ref(),
                warm_pool,
                ech,
            )?;
            out.set_alter_id(*alter_id)?;
            out.framing = super::vmess::Framing {
                padding: node
                    .extra
                    .get(crate::config::v2ray::VMESS_PADDING)
                    .is_some_and(|v| v == "true"),
                authenticated_length: node
                    .extra
                    .get(crate::config::v2ray::VMESS_AUTH_LEN)
                    .is_some_and(|v| v == "true"),
            };
            Ok(SharedOutbound(Arc::new(out)).with_retry(DEFAULT_RETRY_ATTEMPTS))
        }

        // QUIC-based protocols: no outer retry wrapper.
        // TuicOutbound::get_connection() caches the QUIC connection and reconnects
        // automatically when it detects the connection is closed. Outer retry would
        // only add multiples of the QUIC handshake timeout on dead servers.
        ProxyProtocol::Tuic {
            uuid,
            password,
            congestion_control,
            relay,
            heartbeat_ms,
            ..
        } => {
            let tls_config = node.transport.as_ref().and_then(|t| t.tls.as_ref());
            let pin = node
                .extra
                .get(crate::config::v2ray::TUIC_CERT_PIN)
                .map(|p| crate::config::v2ray::parse_tuic_certificate_pin(p))
                .transpose()?;
            let mut out = TuicOutbound::new_pinned(
                (&node.server, node.port),
                uuid,
                password,
                congestion_control,
                tls_config,
                pin,
                node.extra
                    .get(crate::config::v2ray::TUIC_ZERO_RTT)
                    .is_some_and(|v| v == "true"),
            )?;
            out.set_ech(ech);
            out.relay = *relay;
            if let Some(ms) = heartbeat_ms.filter(|ms| *ms > 0) {
                anyhow::ensure!(
                    ms <= i64::MAX as u64 / 1_000_000 + 1,
                    "TUIC heartbeat exceeds duration range"
                );
                out.heartbeat = std::time::Duration::from_millis(ms);
            }
            Ok(SharedOutbound(Arc::new(out)))
        }

        ProxyProtocol::Hysteria2 { .. } => {
            let resolver = subscription_resolver(policy)?;
            Ok(SharedOutbound(Arc::new(build_hysteria2(
                node, ech, resolver,
            )?)))
        }
    }
}

fn subscription_resolver(policy: Option<ServerDns>) -> Result<Option<Arc<DnsResolver>>> {
    policy
        .map(|p| Ok(Arc::new(DnsResolver::with_config(p.config()?))))
        .transpose()
}

fn build_hysteria2(
    node: &Node,
    ech: Option<crate::config::ech::EchSource>,
    resolver: Option<Arc<DnsResolver>>,
) -> Result<Hysteria2Outbound> {
    let ProxyProtocol::Hysteria2 { password, obfs, .. } = &node.protocol else {
        anyhow::bail!("Expected Hysteria2 node");
    };
    let mut out = Hysteria2Outbound::new_options(
        &node.server,
        node.port,
        password,
        node.transport.as_ref().and_then(|t| t.tls.as_ref()),
        &node.extra,
    )?;
    out.ech = ech;
    out.server_dns = resolver;
    out.configure_socket(obfs.as_ref(), &node.extra)?;
    Ok(out)
}

/// Race complete, independent HTTPS checks. A peer accepting QUIC but unable
/// to reach the Internet must not win. Publish the exact session that passed.
pub(super) async fn recover_hysteria2<F: std::future::Future<Output = Result<u32>>>(
    node: &Node,
    probe: impl Fn(SharedOutbound) -> F + Copy,
) -> Result<(SharedOutbound, u32)> {
    let resolver = subscription_resolver(ServerDns::from_node(node)?)?;
    let ips = super::transport::fresh_proxy_endpoint_ips(&node.server, resolver.as_deref()).await?;
    let addresses: Vec<_> = ips
        .into_iter()
        .map(|ip| std::net::SocketAddr::new(ip, node.port))
        .collect();
    let ech = crate::config::ech::EchSource::from_node(node)?;
    super::transport::race_addresses(&addresses, |addr| {
        let (ech, resolver) = (ech.clone(), resolver.clone());
        async move {
            let out = Arc::new(build_hysteria2(node, ech, resolver)?);
            out.set_verification_address(Some(addr));
            let candidate = apply_traffic_policy(node, SharedOutbound(out.clone()))?;
            let ms = probe(candidate.clone()).await?;
            out.set_verification_address(None);
            Ok((candidate, ms))
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{TlsConfig, TransportConfig, TransportType};

    #[test]
    fn vision_requires_native_tls_and_rejects_unknown_flows() {
        let prefix = "vless://00000000-0000-0000-0000-000000000001@vpn.example.invalid:443?";
        for (query, accepted) in [
            ("security=tls&type=tcp&flow=xtls-rprx-vision", true),
            ("security=tls&type=tcp&flow=unrecognized-flow", false),
            ("security=tls&type=ws&flow=xtls-rprx-vision", false),
            ("security=none&type=tcp&flow=xtls-rprx-vision", false),
        ] {
            let node = crate::parse_vless_uri(&format!("{prefix}{query}")).unwrap();
            assert_eq!(create_outbound_unwarmed(&node).is_ok(), accepted);
        }
    }

    #[test]
    fn test_create_vless_outbound() {
        let node = Node {
            name: "test-vless".to_string(),
            server: "server.com".to_string(),
            port: 443,
            protocol: ProxyProtocol::VLess {
                uuid: "550e8400-e29b-41d4-a716-446655440000".to_string(),
                flow: None,
                udp: false,
            },
            transport: Some(TransportConfig {
                grpc: None,
                xhttp: None,
                transport_type: TransportType::Tls,
                tls: Some(TlsConfig {
                    sni: Some("server.com".to_string()),
                    skip_cert_verify: false,
                    alpn: None,
                    fingerprint: None,
                }),
                ws: None,
                reality: None,
            }),
            latency_ms: None,
            tags: vec![],
            extra: Default::default(),
        };

        let outbound = create_outbound(&node).unwrap();
        assert_eq!(outbound.0.name(), "vless");
    }

    #[test]
    fn test_create_trojan_outbound() {
        let node = Node {
            name: "test-trojan".to_string(),
            server: "trojan.server.com".to_string(),
            port: 443,
            protocol: ProxyProtocol::Trojan {
                password: "my_password".to_string(),
                udp: false,
            },
            transport: Some(TransportConfig {
                grpc: None,
                xhttp: None,
                transport_type: TransportType::Tls,
                tls: Some(TlsConfig {
                    sni: Some("trojan.server.com".to_string()),
                    skip_cert_verify: false,
                    alpn: None,
                    fingerprint: None,
                }),
                ws: None,
                reality: None,
            }),
            latency_ms: None,
            tags: vec![],
            extra: Default::default(),
        };

        let outbound = create_outbound(&node).unwrap();
        assert_eq!(outbound.0.name(), "trojan");
    }

    #[test]
    fn test_create_ss_outbound() {
        let node = Node {
            name: "test-ss".to_string(),
            server: "ss.server.com".to_string(),
            port: 8388,
            protocol: ProxyProtocol::Shadowsocks {
                cipher: "aes-256-gcm".to_string(),
                password: "password123".to_string(),
                udp: false,
                shadow_tls: None,
            },
            transport: None,
            latency_ms: None,
            tags: vec![],
            extra: Default::default(),
        };

        let outbound = create_outbound(&node).unwrap();
        assert_eq!(outbound.0.name(), "shadowsocks");
    }
}
