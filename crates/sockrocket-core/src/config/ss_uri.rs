use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose};
use std::collections::HashMap;

use super::model::{Node, ProxyProtocol, ShadowTlsConfig};

fn decode_base64(value: &str) -> Result<String> {
    let bytes = super::decode_base64(value.trim().as_bytes())
        .map_err(|_| anyhow::anyhow!("Invalid SS base64"))?;
    String::from_utf8(bytes).context("Invalid SS credential encoding")
}

pub(super) fn parse_options(options: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut chars = options.chars();
    let mut fields = serde_json::Map::new();
    while !chars.as_str().is_empty() {
        let mut key = None;
        let mut field = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => field.push(chars.next().context("Incomplete SS plugin escape")?),
                ';' => break,
                '=' if key.is_none() => key = Some(std::mem::take(&mut field)),
                _ => field.push(c),
            }
        }
        let Some(key) = key else {
            ensure!(
                matches!(field.as_str(), "tls" | "skip-cert-verify" | "mux"),
                "Missing SS plugin option value"
            );
            ensure!(
                fields.insert(field, true.into()).is_none(),
                "Duplicate SS plugin option"
            );
            continue;
        };
        if key == "header" {
            let (k, v) = field.split_once(':').context("Invalid plugin header")?;
            let headers = fields
                .entry("headers")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .context("Invalid header map")?;
            ensure!(
                headers.insert(k.trim().into(), v.trim().into()).is_none(),
                "Duplicate header"
            );
            continue;
        }
        ensure!(
            fields.insert(key, field.into()).is_none(),
            "Duplicate shadow-tls option"
        );
    }
    Ok(fields)
}

fn parse_shadow(options: &str) -> Result<ShadowTlsConfig> {
    let mut fields: HashMap<String, String> =
        serde_json::from_value(parse_options(options)?.into())?;
    if let Some(version) = fields.remove("version") {
        ensure!(version == "3", "Only shadow-tls v3 is supported");
    }
    let host = fields
        .remove("host")
        .filter(|v| !v.is_empty())
        .context("Missing shadow-tls host")?;
    let password = fields
        .remove("password")
        .filter(|v| !v.is_empty())
        .context("Missing shadow-tls password")?;
    let skip_cert_verify = fields
        .remove("skip-cert-verify")
        .map(|v| v.parse())
        .transpose()
        .context("Invalid shadow-tls skip-cert-verify")?
        .unwrap_or(false);
    ensure!(fields.is_empty(), "Unsupported shadow-tls option");
    Ok(ShadowTlsConfig {
        host,
        password,
        skip_cert_verify,
    })
}

pub fn parse_ss_uri(uri: &str) -> Result<Node> {
    let body = uri.strip_prefix("ss://").context("Not an ss:// URI")?;
    let (body, label) = body
        .split_once('#')
        .map_or((body, None), |(s, n)| (s, Some(n)));
    let (authority, query) = body.split_once('?').unwrap_or((body, ""));
    let (cipher, password, endpoint) =
        if let Some((userinfo, endpoint)) = authority.rsplit_once('@') {
            let (cipher, password) = match userinfo.split_once(':') {
                Some((method, password)) => (
                    urlencoding::decode(method)?.into_owned(),
                    urlencoding::decode(password)?.into_owned(),
                ),
                None => {
                    let credentials = decode_base64(&urlencoding::decode(userinfo)?)?;
                    let (method, password) = credentials
                        .split_once(':')
                        .context("Invalid SS credentials")?;
                    (method.to_owned(), password.to_owned())
                }
            };
            (cipher, password, endpoint.to_owned())
        } else {
            let legacy = decode_base64(authority)?;
            let (credentials, endpoint) = legacy
                .rsplit_once('@')
                .context("Invalid legacy SS endpoint")?;
            let (method, password) = credentials
                .split_once(':')
                .context("Invalid legacy SS credentials")?;
            (method.to_owned(), password.to_owned(), endpoint.to_owned())
        };
    let addr = url::Url::parse(&format!("scheme://{endpoint}")).context("Invalid SS endpoint")?;
    ensure!(
        addr.username().is_empty() && addr.password().is_none() && matches!(addr.path(), "" | "/"),
        "Invalid SS endpoint"
    );
    let server = addr
        .host_str()
        .context("Missing SS host")?
        .trim_matches(['[', ']'])
        .to_owned();
    let mut shadow_tls = None;
    let mut extra = HashMap::new();
    let mut udp = None;
    let mut uot = None;
    let mut uot_version = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if matches!(key.as_ref(), "udp" | "udp-over-tcp" | "uot") {
            let flag = match value.as_ref() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => anyhow::bail!("Invalid SS UDP flag"),
            };
            let slot = if key == "udp" { &mut udp } else { &mut uot };
            ensure!(
                slot.replace(flag).is_none_or(|prev| prev == flag),
                "Conflicting SS UDP flags"
            );
        } else if key == "udp-over-tcp-version" {
            ensure!(
                uot_version.replace(value.parse::<u8>()?).is_none(),
                "Duplicate SS UoT version"
            );
        } else if key == "plugin" {
            ensure!(
                shadow_tls.is_none() && extra.is_empty(),
                "Duplicate SS plugin"
            );
            let (name, opts) = value.split_once(';').unwrap_or((&value, ""));
            if name == "shadow-tls" {
                shadow_tls = Some(parse_shadow(opts)?);
            } else {
                super::ss_plugin::Plugin::parse(name, parse_options(opts)?, &server)?
                    .save(&mut extra)?;
            }
        }
    }
    if uot == Some(true) {
        super::ss_plugin::save_uot(&mut extra, uot_version.unwrap_or(1), shadow_tls.is_some())?;
    }
    Ok(Node {
        name: label
            .map(super::model::decode_display_name)
            .unwrap_or_else(|| format!("SS-{server}")),
        server,
        port: addr.port().unwrap_or(8388),
        protocol: ProxyProtocol::Shadowsocks {
            cipher,
            password,
            udp: udp.unwrap_or(true),
            shadow_tls,
        },
        transport: None,
        latency_ms: None,
        tags: vec![],
        extra,
    })
}

fn escape_option(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | ';' | '=' | ':') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

pub(super) fn share_uri(
    node: &Node,
    cipher: &str,
    password: &str,
    shadow: Option<&ShadowTlsConfig>,
    name: &str,
) -> String {
    let userinfo = if cipher.starts_with("2022-") {
        format!(
            "{}:{}",
            urlencoding::encode(cipher),
            urlencoding::encode(password)
        )
    } else {
        general_purpose::URL_SAFE_NO_PAD.encode(format!("{cipher}:{password}"))
    };
    let endpoint = crate::proxy::transport::format_host_port(&node.server, node.port);
    let mut uri = format!("ss://{userinfo}@{endpoint}");
    if let Some(shadow) = shadow {
        let mut plugin = format!(
            "shadow-tls;version=3;host={};password={}",
            escape_option(&shadow.host),
            escape_option(&shadow.password)
        );
        if shadow.skip_cert_verify {
            plugin.push_str(";skip-cert-verify=true");
        }
        uri.push_str("/?plugin=");
        uri.push_str(&urlencoding::encode(&plugin));
    } else if let Ok(Some(plugin)) = super::ss_plugin::Plugin::load(&node.extra) {
        let obfs = plugin.name() == "obfs";
        let mut encoded = if obfs {
            "obfs-local".to_string()
        } else {
            plugin.name().to_string()
        };
        for (k, v) in plugin.options() {
            if let Some(headers) = v.as_object() {
                for (name, value) in headers {
                    encoded.push_str(&format!(
                        ";header={}",
                        escape_option(&format!("{name}:{}", value.as_str().unwrap_or_default()))
                    ));
                }
            } else {
                let key = match (obfs, k.as_str()) {
                    (true, "mode") => "obfs",
                    (true, "host") => "obfs-host",
                    _ => k.as_str(),
                };
                let value = if key == "mux" {
                    u8::from(v.as_bool().expect("mux option is boolean")).to_string()
                } else {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                };
                encoded.push_str(&format!(";{key}={}", escape_option(&value)));
            }
        }
        uri.push_str("/?plugin=");
        uri.push_str(&urlencoding::encode(&encoded));
    }
    if matches!(
        &node.protocol,
        ProxyProtocol::Shadowsocks { udp: false, .. }
    ) {
        uri.push_str(if uri.contains('?') {
            "&udp=0"
        } else {
            "/?udp=0"
        });
    }
    if let Ok(Some(version)) = super::ss_plugin::uot_version(&node.extra) {
        uri.push_str(if uri.contains('?') { "&" } else { "/?" });
        uri.push_str(&format!("udp-over-tcp=true&udp-over-tcp-version={version}"));
    }
    uri.push('#');
    uri.push_str(name);
    uri
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::v2ray::node_to_share_uri;
    use shadowsocks::ServerConfig;

    #[test]
    fn sip002_shadow_tls_and_2022_interoperate_with_shadowsocks_rust() {
        let password = general_purpose::STANDARD.encode([0xfb; 32]);
        let mut node = parse_ss_uri(&format!(
            "ss://2022-blake3-aes-256-gcm:{}@[2001:db8::2]:443#fixture",
            urlencoding::encode(&password)
        ))
        .unwrap();
        let ProxyProtocol::Shadowsocks { shadow_tls, .. } = &mut node.protocol else {
            unreachable!()
        };
        *shadow_tls = Some(ShadowTlsConfig {
            host: "front.example.invalid".into(),
            password: r"a;:b=c\d+%".into(),
            skip_cert_verify: true,
        });
        let url = node_to_share_uri(&node);
        let external = ServerConfig::from_url(&url).unwrap();
        assert_eq!(external.password(), password);
        let plugin = external.plugin().unwrap();
        assert_eq!(plugin.plugin, "shadow-tls");
        assert!(
            plugin
                .plugin_opts
                .as_deref()
                .unwrap()
                .contains(r"password=a\;\:b\=c\\d+%")
        );
        let restored = parse_ss_uri(&external.to_url()).unwrap();
        assert_eq!(restored.server, "2001:db8::2");
        assert_eq!(node_to_share_uri(&restored), url);
    }

    #[test]
    fn legacy_and_url_safe_credentials_preserve_delimiters() {
        let password = "???>@x";
        for engine in [general_purpose::STANDARD, general_purpose::URL_SAFE_NO_PAD] {
            let user = engine.encode(format!("aes-128-gcm:{password}"));
            let legacy = engine.encode(format!("aes-128-gcm:{password}@localhost:8388"));
            for body in [format!("{user}@localhost:8388"), legacy] {
                let node = parse_ss_uri(&format!("ss://{body}")).unwrap();
                let external = ServerConfig::from_url(&node_to_share_uri(&node)).unwrap();
                assert_eq!(external.password(), password);
            }
        }
    }

    #[test]
    fn uot_versions_survive_import_storage_and_export() {
        use crate::config::ss_plugin::uot_version;
        use serde_json::json;
        let mut out = json!({
            "type":"shadowsocks", "server":"ss.example.invalid", "server_port":8388,
            "method":"aes-128-gcm", "password":"test"
        });
        for (setting, version) in [
            (json!(true), Some(2)),
            (json!({"enabled":true}), Some(2)),
            (json!({"enabled":true,"version":1}), Some(1)),
            (json!({"enabled":true,"version":2}), Some(2)),
            (json!(false), None),
            (json!({"enabled":false,"version":2}), None),
        ] {
            out["udp_over_tcp"] = setting;
            let node = crate::parse_singbox_outbound(&out.to_string())
                .unwrap()
                .unwrap();
            assert_eq!(uot_version(&node.extra).unwrap(), version);
            let native: Node =
                serde_yaml::from_str(&serde_yaml::to_string(&node).unwrap()).unwrap();
            let yaml = crate::export_clash_config(std::slice::from_ref(&node));
            let clash = crate::parse_clash_config(&yaml).unwrap().remove(0);
            let shared = parse_ss_uri(&node_to_share_uri(&node)).unwrap();
            for roundtrip in [native, clash, shared] {
                assert_eq!(
                    crate::node_fingerprint(&roundtrip),
                    crate::node_fingerprint(&node)
                );
                crate::create_outbound_unwarmed(&roundtrip).unwrap();
            }
        }
        for invalid in [
            json!({"enabled":true,"version":3}),
            json!("true"),
            json!({"enabled":"yes"}),
        ] {
            out["udp_over_tcp"] = invalid;
            assert!(crate::parse_singbox_outbound(&out.to_string()).is_err());
        }
        out["udp_over_tcp"] = json!(false);
        out["tls"] = json!({"enabled":true});
        assert!(crate::parse_singbox_outbound(&out.to_string()).is_err());
    }

    #[test]
    fn uot_clash_defaults_to_v1_and_keeps_udp_policy_with_plugins() {
        let nodes = crate::parse_clash_config(r#"
proxies:
  - &base {name: ss, type: ss, server: server.invalid, port: 443, cipher: aes-128-gcm, password: test, udp-over-tcp: true}
  - {<<: *base, name: paused, udp: false, plugin: obfs, plugin-opts: {mode: http, host: cover.invalid}}
  - {<<: *base, name: invalid, udp-over-tcp-version: 3}
  - {<<: *base, name: conflict, plugin: shadow-tls, plugin-opts: {version: 3, host: tls.invalid, password: wrapper}}
  - {<<: *base, name: bad-transport, tls: true, network: ws}
"#).unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].protocol.supports_udp());
        assert!(!nodes[1].protocol.supports_udp());
        for node in &nodes {
            let uri = node_to_share_uri(node);
            let restored = parse_ss_uri(&uri).unwrap();
            assert_eq!(
                crate::config::ss_plugin::uot_version(&restored.extra).unwrap(),
                Some(1)
            );
            assert_eq!(
                crate::node_fingerprint(&restored),
                crate::node_fingerprint(node)
            );
        }
        for bad in [
            "udp-over-tcp=true&udp-over-tcp-version=7",
            "uot=1&udp-over-tcp=false",
            "udp=invalid",
            "uot=1&plugin=shadow-tls%3Bhost%3Dfoo%3Bpassword%3Dbar",
        ] {
            assert!(
                parse_ss_uri(&format!("ss://aes-128-gcm:test@example.invalid:443/?{bad}")).is_err()
            );
        }
    }

    #[test]
    fn sip002_exports_numeric_mux_for_v2ray_plugin() {
        for value in ["0", "1"] {
            let node = parse_ss_uri(&format!("ss://aes-128-gcm:test@example.invalid:8388/?plugin=v2ray-plugin%3Btls%3Bmux%3D{value}")).unwrap();
            let uri = node_to_share_uri(&node);
            let url = url::Url::parse(&uri).unwrap();
            let (_, options) = url.query_pairs().find(|(key, _)| key == "plugin").unwrap();
            assert!(
                options
                    .split(';')
                    .any(|field| field == format!("mux={value}"))
            );
            assert_eq!(node.extra, parse_ss_uri(&uri).unwrap().extra);
        }
    }

    #[test]
    fn unsupported_or_malformed_plugin_never_becomes_plain_ss() {
        for query in [
            "plugin=unrecognized",
            "plugin=shadow-tls%3Bhost%3Dexample.invalid%3Bpassword",
            "plugin=obfs-local%3Bobfs-host",
            "plugin=shadow-tls%3Bhost%3Dfoo",
            "plugin=shadow-tls%3Bhost%3Dfoo%3Bpassword%3Dbar%3Bversion%3D2",
            "plugin=shadow-tls%3Bhost%3Dfoo%3Bpassword%3Dbar&plugin=unrecognized",
        ] {
            assert!(
                parse_ss_uri(&format!(
                    "ss://aes-128-gcm:test@example.invalid:8388/?{query}"
                ))
                .is_err()
            );
        }
    }
}
