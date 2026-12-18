//! Canonical ECH input shared by file imports, stored nodes and transports.
use super::model::{Node, ProxyProtocol, TransportType};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustls::client::EchConfig;
use serde::{Deserialize, Serialize};

pub(crate) const KEY: &str = "tls_ech";

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Options {
    #[serde(default, alias = "enable")]
    enabled: bool,
    #[serde(default, alias = "query-server-name")]
    query_server_name: Option<String>,
    // Preserve an explicit Xray resolver on native Clash round trips.
    #[serde(default, rename = "sockrocket-query-server")]
    query_server: Option<String>,
    #[serde(default)]
    config: Option<ConfigText>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ConfigText {
    One(String),
    Lines(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EchSource {
    Inline(String),
    Dns(String),
    DnsAt { name: String, resolver: String },
}

impl Options {
    pub(super) fn attach(&self, node: &mut Node) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let tls = node
            .transport
            .as_ref()
            .and_then(|t| t.tls.as_ref())
            .context("ECH requires TLS")?;
        let source = if let Some(text) = &self.config {
            ensure!(self.query_server.is_none(), "Conflicting ECH sources");
            let text = match text {
                ConfigText::One(s) => s.clone(),
                ConfigText::Lines(v) => v.join("\n"),
            };
            let text = text.trim();
            let body = if text.starts_with("-----BEGIN") {
                text.strip_prefix("-----BEGIN ECH CONFIGS-----")
                    .and_then(|t| t.trim_end().strip_suffix("-----END ECH CONFIGS-----"))
                    .context("Invalid ECH PEM")?
            } else {
                text
            };
            let bytes =
                super::decode_base64(body.split_ascii_whitespace().collect::<String>().as_bytes())
                    .context("Invalid ECH encoding")?;
            decode_list(&bytes)?;
            EchSource::Inline(STANDARD.encode(bytes))
        } else {
            let name = self
                .query_server_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .or(tls.sni.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or(&node.server);
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if let Some(resolver) = &self.query_server {
                EchSource::DnsAt {
                    name,
                    resolver: resolver.clone(),
                }
            } else {
                EchSource::Dns(name)
            }
        };
        // Both formats use a fixed interval when no upper bound is specified.
        if matches!(node.protocol, ProxyProtocol::Hysteria2 { .. })
            && let Some(interval) = node.extra.get(super::v2ray::HY2_HOP_INTERVAL).cloned()
        {
            node.extra
                .entry(super::v2ray::HY2_HOP_MAX.into())
                .or_insert(interval);
        }
        node.extra
            .insert(KEY.into(), serde_json::to_string(&source)?);
        EchSource::from_node(node)?;
        Ok(())
    }
}

/// Xray's echConfigList can be a fixed list or [query-name+]resolver-URL.
/// A plain query name also round-trips nodes that use local bootstrap DNS.
pub(super) fn attach_xray(node: &mut Node, config: &str) -> Result<()> {
    if config.is_empty() {
        return Ok(());
    }
    let mut options = Options {
        enabled: true,
        ..Default::default()
    };
    if let Some((prefix, _)) = config.split_once("://") {
        let resolver = if prefix.contains('+') {
            let (name, resolver) = config.split_once('+').context("Missing ECH resolver")?;
            validate_name(name)?;
            options.query_server_name = Some(name.into());
            resolver
        } else {
            config
        };
        options.query_server = Some(resolver.into());
    } else if config.contains('.') {
        validate_name(config)?;
        options.query_server_name = Some(config.into());
    } else {
        options.config = Some(ConfigText::One(config.into()));
    }
    options.attach(node)
}

pub(crate) fn decode_list(bytes: &[u8]) -> Result<EchConfig> {
    ensure!(
        bytes.len() >= 2 && bytes.len() - 2 == u16::from_be_bytes([bytes[0], bytes[1]]) as usize,
        "Invalid ECHConfigList length"
    );
    Ok(EchConfig::new(
        bytes.into(),
        crate::proxy::ech_hpke::SUITES,
    )?)
}

impl EchSource {
    pub(crate) fn from_node(node: &Node) -> Result<Option<Self>> {
        let Some(value) = node.extra.get(KEY) else {
            return Ok(None);
        };
        let transport = node
            .transport
            .as_ref()
            .context("ECH requires TLS transport")?;
        let tls = transport.tls.as_ref().context("ECH requires TLS")?;
        ensure!(
            transport.reality.is_none()
                && matches!(
                    node.protocol,
                    ProxyProtocol::AnyTls { .. }
                        | ProxyProtocol::Hysteria2 { .. }
                        | ProxyProtocol::VMess { .. }
                        | ProxyProtocol::VLess { .. }
                        | ProxyProtocol::Trojan { .. }
                        | ProxyProtocol::Tuic { .. }
                )
                && transport.transport_type != TransportType::Reality,
            "Unsupported ECH protocol or transport"
        );
        validate_name(
            tls.sni
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&node.server),
        )?;
        let source: Self = serde_json::from_str(value)?;
        match &source {
            Self::Dns(name) => validate_name(name)?,
            Self::DnsAt { name, resolver } => {
                validate_name(name)?;
                crate::dns::ech::resolver_endpoint(resolver)?;
            }
            Self::Inline(data) => {
                decode_list(&STANDARD.decode(data)?)?;
            }
        }
        Ok(Some(source))
    }

    pub(crate) async fn resolve(&self) -> Result<EchConfig> {
        match self {
            Self::Inline(data) => decode_list(&STANDARD.decode(data)?),
            Self::Dns(name) => crate::dns::ech::resolve_ech(name, None).await,
            Self::DnsAt { name, resolver } => {
                crate::dns::ech::resolve_ech(name, Some(resolver)).await
            }
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    rustls::pki_types::DnsName::try_from(name).context("ECH requires a DNS name")?;
    ensure!(
        name.parse::<std::net::IpAddr>().is_err(),
        "ECH requires a DNS name"
    );
    Ok(())
}

#[cfg(test)]
pub(crate) const TEST_CONFIG: &str = "AEX+DQBBBwAgACAGZMVaJiJ687LG59qTwtJ30n31zx+XNDanrl5HRgJJPQAIAAEAAQABAANADnB1YmxpYy5leGFtcGxlAAA=";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{clash, dedup, export, singbox};
    use serde_json::json;

    #[test]
    fn vless_trojan_and_tuic_preserve_ech_through_clash_and_dialer_setup() {
        for kind in ["vless", "trojan", "tuic"] {
            let input = json!({
                "type":kind, "server":"private.example", "server_port":443,
                "uuid":"00000000-0000-4000-8000-000000000001", "password":"fixture",
                "tls":{"enabled":true, "ech":{"enabled":true,"config":TEST_CONFIG}}
            });
            let node = singbox::parse_singbox_outbound(&input.to_string())
                .unwrap()
                .unwrap();
            assert!(matches!(
                EchSource::from_node(&node).unwrap(),
                Some(EchSource::Inline(_))
            ));
            let output = export::export_clash_config(std::slice::from_ref(&node));
            let restored = clash::parse_clash_config(&output).unwrap().pop().unwrap();
            assert_eq!(node.extra[KEY], restored.extra[KEY]);
            crate::create_outbound_unwarmed(&restored).unwrap();
        }
    }

    #[test]
    fn explicit_resolver_preserves_name_and_endpoint_and_rejects_unsafe_settings() {
        let uri = "vless://00000000-0000-4000-8000-000000000001@private.example:443?security=tls";
        for (source, lookup) in [
            ("keys.example+https://1.1.1.1/dns-query", "keys.example"),
            ("udp://1.1.1.1:53", "private.example"),
        ] {
            let mut node = crate::parse_vless_uri(uri).unwrap();
            attach_xray(&mut node, source).unwrap();
            let output = export::export_clash_config(std::slice::from_ref(&node));
            let restored = clash::parse_clash_config(&output).unwrap().pop().unwrap();
            assert_eq!(node.extra[KEY], restored.extra[KEY]);
            assert!(matches!(EchSource::from_node(&restored).unwrap(),
                Some(EchSource::DnsAt {name,resolver}) if name == lookup && source.ends_with(&resolver)
            ));
        }
        for source in [
            "udp://127.0.0.1",
            "h2c://dns.example",
            "required-but-unsupported",
        ] {
            assert!(attach_xray(&mut crate::parse_vless_uri(uri).unwrap(), source).is_err());
        }
        let mut plain = crate::parse_vless_uri(uri.split_once('?').unwrap().0).unwrap();
        assert!(attach_xray(&mut plain, TEST_CONFIG).is_err());
    }

    #[test]
    fn inline_and_dns_nodes_roundtrip_without_losing_ech() {
        for ech in [
            json!({"enabled":true,"config":["-----BEGIN ECH CONFIGS-----",TEST_CONFIG,"-----END ECH CONFIGS-----"]}),
            json!({"enabled":true,"query_server_name":"KEY.Example."}),
        ] {
            let mut input = json!({"type":"anytls","tag":"test","server":"private.example","server_port":443,"password":"test","tls":{"enabled":true,"ech":ech}});
            let node = singbox::parse_singbox_outbound(&input.to_string())
                .unwrap()
                .unwrap();
            let output = export::export_clash_config(std::slice::from_ref(&node));
            let restored = clash::parse_clash_config(&output).unwrap().pop().unwrap();
            assert_eq!(node.extra[KEY], restored.extra[KEY]);
            assert_eq!(
                dedup::node_fingerprint(&node),
                dedup::node_fingerprint(&restored)
            );
            input["tls"]["ech"] = json!({"enabled":false});
            let plain = singbox::parse_singbox_outbound(&input.to_string())
                .unwrap()
                .unwrap();
            assert!(!plain.extra.contains_key(KEY));
            assert_ne!(
                dedup::node_fingerprint(&plain),
                dedup::node_fingerprint(&node)
            );
        }
    }
}
