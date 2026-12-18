//! Versioned connection identities and migration of saved node references.
use super::{
    dedup,
    model::{Node, ProxyProtocol, TransportType},
};
use serde_json::Value;
use std::collections::HashMap;

fn lowercase_field(value: &mut Value, key: &str) {
    if let Some(Value::String(text)) = value.get_mut(key) {
        *text = text.to_ascii_lowercase();
    }
}

pub(super) fn fingerprint(node: &Node) -> String {
    fingerprints(node, false).0
}

// Return an old v2 key only when loading saved references that need migration.
// URI imports can spell the same endpoint differently from file imports.
fn fingerprints(node: &Node, migrate: bool) -> (String, Option<String>) {
    let mut protocol = serde_json::to_value(&node.protocol).expect("serializable protocol");
    for key in ["uuid", "cipher"] {
        lowercase_field(&mut protocol, key);
    }
    if let Some(shadow) = protocol.get_mut("shadow_tls") {
        lowercase_field(shadow, "host");
    }
    let mut transport = serde_json::to_value(&node.transport).expect("serializable transport");
    if let Some(ws) = transport.get_mut("ws") {
        lowercase_field(ws, "host");
    }
    for kind in ["tls", "reality"] {
        if let Some(settings) = transport.get_mut(kind) {
            lowercase_field(settings, "sni");
        }
    }
    let extra = [
        super::ech::KEY,
        super::ss_plugin::KEY,
        super::ss_plugin::UOT_VERSION,
        super::v2ray::VLESS_ENCRYPTION,
        crate::proxy::vless::PACKET_ENCODING,
        super::v2ray::TLS_CERT_PIN,
        super::v2ray::TUIC_CERT_PIN,
        super::v2ray::TUIC_ZERO_RTT,
        super::v2ray::UDP_ONLY,
        super::v2ray::VMESS_PADDING,
        super::v2ray::VMESS_AUTH_LEN,
        super::v2ray::HY2_UP,
        super::v2ray::HY2_DOWN,
        super::v2ray::HY2_FAST_OPEN,
        super::v2ray::HY2_MPORT,
        super::v2ray::HY2_HOP_INTERVAL,
        super::v2ray::HY2_HOP_MAX,
        super::v2ray::HY2_CLIENT_FP_HINT,
        super::server_dns::KEY,
    ]
    .into_iter()
    .filter_map(|key| {
        let value = node.extra.get(key)?;
        Some((key.to_owned(), Value::String(value.clone())))
    })
    .collect();
    let mut value = Value::Array(vec![
        Value::String(node.server.to_ascii_lowercase()),
        Value::from(node.port),
        protocol,
        transport,
        Value::Object(extra),
    ]);
    // Preserve persisted identities even when serde_json's preserve_order feature is enabled.
    value.sort_all_objects();
    let hash = |identity: &Value| {
        format!(
            "v2:{}",
            dedup::node_public_id(&serde_json::to_string(identity).expect("identity JSON"))
        )
    };
    let bare_ip = node
        .server
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .filter(|v| v.parse::<std::net::Ipv6Addr>().is_ok());
    let transport = node.transport.as_ref();
    // TUIC always runs over QUIC. Keep the existing Clash/sing-box TLS key.
    let tuic_quic = matches!(node.protocol, ProxyProtocol::Tuic { .. })
        && transport.is_some_and(|t| t.transport_type == TransportType::Quic);
    let missing_host = transport
        .and_then(|t| t.ws.as_ref())
        .filter(|ws| ws.host.as_deref().is_none_or(str::is_empty))
        .and_then(|ws| ws.effective_host());
    let previous = (migrate && (bare_ip.is_some() || tuic_quic || missing_host.is_some()))
        .then(|| hash(&value));
    if let Some(ip) = bare_ip {
        value[0] = Value::String(ip.to_ascii_lowercase());
    }
    if tuic_quic {
        value[3]["type"] = Value::String("tls".into());
    }
    if let Some(host) = missing_host {
        value[3]["ws"]["host"] = Value::String(host.to_ascii_lowercase());
    }
    (hash(&value), previous)
}

const RULE_TARGET_FIELDS: [&str; 3] = ["rules", "device_rule_groups", "remote_rules"];

/// Upgrade only references, preserving unknown Merlin settings and node order.
/// Ambiguous old identities retain the first node, exactly as the old lookup
/// did. New identities can distinguish all variants after migration.
pub fn migrate_references(raw: &mut serde_yaml::Value) -> Result<bool, serde_yaml::Error> {
    let Some(map) = raw.as_mapping_mut() else {
        return Ok(false);
    };
    let key = |s: &str| serde_yaml::Value::String(s.into());
    let has_references = map
        .get(key("groups"))
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|v| !v.is_empty())
        || RULE_TARGET_FIELDS.iter().any(|field| {
            map.get(key(field))
                .and_then(serde_yaml::Value::as_sequence)
                .is_some_and(|rules| {
                    rules.iter().any(|rule| {
                        rule.get("target")
                            .and_then(serde_yaml::Value::as_str)
                            .is_some_and(|t| t.starts_with("node:"))
                    })
                })
        });
    if !has_references {
        return Ok(false);
    }
    let nodes: Vec<Node> = serde_yaml::from_value(
        map.get(key("nodes"))
            .cloned()
            .unwrap_or(serde_yaml::Value::Sequence(vec![])),
    )?;
    let mut members = HashMap::new();
    for node in &nodes {
        let old = dedup::legacy_node_fingerprint(node);
        let (new, previous) = fingerprints(node, true);
        if let Some(previous) = previous {
            members.insert(previous, new.clone());
        }
        members.entry(old).or_insert(new);
    }
    Ok(remap_references(map, &members))
}

pub(super) fn rule_target_migrations(members: &HashMap<String, String>) -> HashMap<String, String> {
    members
        .iter()
        .map(|(old, new)| {
            (
                format!("node:{}", dedup::node_public_id(old)),
                format!("node:{}", dedup::node_public_id(new)),
            )
        })
        .collect()
}

/// Preserve group selections and direct node rule targets when a node's
/// connection fingerprint changes during an import.
pub fn remap_references(map: &mut serde_yaml::Mapping, members: &HashMap<String, String>) -> bool {
    if members.is_empty() {
        return false;
    }
    let targets = rule_target_migrations(members);
    let key = |s: &str| serde_yaml::Value::String(s.into());
    let mut changed = false;
    let mut replace = |value: &mut serde_yaml::Value, replacements: &HashMap<String, String>| {
        if let Some(new) = value.as_str().and_then(|s| replacements.get(s)) {
            *value = serde_yaml::Value::String(new.clone());
            changed = true;
        }
    };
    if let Some(groups) = map
        .get_mut(key("groups"))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        for group in groups {
            if let Some(current) = group.get_mut("current") {
                replace(current, members);
            }
            if let Some(list) = group
                .get_mut("members")
                .and_then(serde_yaml::Value::as_sequence_mut)
            {
                for member in list {
                    replace(member, members);
                }
            }
        }
    }
    for field in RULE_TARGET_FIELDS {
        if let Some(rules) = map
            .get_mut(key(field))
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            for rule in rules {
                if let Some(target) = rule.get_mut("target") {
                    replace(target, &targets);
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tuic_uri_legacy_ipv6_references_follow_the_clash_key_once() {
        let mut node = crate::parse_tuic_uri(
            "tuic://00000000-0000-4000-8000-000000000001:fixture@[2001:db8::1]:443?sni=cert.example"
        ).unwrap();
        let mut clash = node.clone();
        clash.transport.as_mut().unwrap().transport_type = TransportType::Tls;
        node.server = "[2001:db8::1]".into();
        let (new, previous) = fingerprints(&node, true);
        let previous = previous.unwrap();
        assert_eq!(new, fingerprint(&clash));
        assert_ne!(new, previous);
        let mut raw = serde_yaml::to_value(json!({
            "nodes":[node],
            "groups":[{"members":[previous], "current": previous}],
            "rules":[{"target":format!("node:{}", dedup::node_public_id(&previous))}]
        }))
        .unwrap();
        assert!(migrate_references(&mut raw).unwrap());
        assert_eq!(raw["groups"][0]["current"].as_str(), Some(new.as_str()));
        assert_eq!(raw["groups"][0]["members"][0].as_str(), Some(new.as_str()));
        assert_eq!(
            raw["rules"][0]["target"],
            format!("node:{}", dedup::node_public_id(&new))
        );
        assert!(!migrate_references(&mut raw).unwrap());
    }
}
