//! The local RPC starts a separate CGI process for each poll. Cache only
//! saved settings in private temporary storage. Runtime observations stay live.
use super::*;

pub(super) fn cache_root() -> PathBuf {
    let scope = content_digest(sockrocket_dir().as_os_str().as_encoded_bytes());
    env::temp_dir().join(format!("sockrocket-status-{scope}"))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SubscriptionMembership {
    hash: u64,
    version: String,
    pub(super) names: Vec<(String, String)>,
    pub(super) members: Vec<(String, String)>,
}

/// The CGI and API share a private snapshot. Match the exact configuration
/// bytes, including same-size edits. Never cache credentials or live counts.
pub(super) fn subscription_membership() -> Option<SubscriptionMembership> {
    let content = fs::read_to_string(conf_path()).ok()?;
    let hash = sockrocket_core::config_content_hash(&content);
    let root = cache_root();
    let path = root.join("members-v1.json");
    let private = storage::private_dir(&root).is_ok();
    if private
        && let Ok(bytes) = fs::read(&path)
        && let Ok(saved) = serde_json::from_slice::<SubscriptionMembership>(&bytes)
        && saved.hash == hash
        && saved.version == env!("CARGO_PKG_VERSION")
    {
        return Some(saved);
    }
    let cfg = sockrocket_core::AppConfig::from_yaml_str(&content).ok()?;
    let names: Vec<_> = cfg
        .subscriptions
        .iter()
        .map(|sub| {
            (
                sockrocket_core::subscription_public_id(&sub.url),
                sockrocket_core::public_traffic_label(&sub.name, "订阅"),
            )
        })
        .collect();
    let owners: std::collections::HashMap<_, _> = cfg
        .subscriptions
        .iter()
        .zip(&names)
        .map(|(sub, (id, _))| (sub.url.as_str(), id))
        .collect();
    let members = cfg
        .nodes
        .iter()
        .filter_map(|node| {
            let url = node
                .extra
                .get(sockrocket_core::SUB_URL_EXTRA_KEY)
                .filter(|url| !url.is_empty())?;
            let id = *owners.get(url.as_str())?;
            Some((
                sockrocket_core::node_public_id(&sockrocket_core::node_fingerprint(node)),
                id.clone(),
            ))
        })
        .collect();
    let saved = SubscriptionMembership {
        hash,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        names,
        members,
    };
    if private && let Ok(json) = serde_json::to_string(&saved) {
        let _ = sockrocket_core::config::storage::atomic_write_private(&path, &json, false);
    }
    Some(saved)
}

fn saved_settings(content: &str, hash: u64, pid: &str, scope: Option<&str>) -> J {
    let rules = !matches!(scope, Some("none" | "network"));
    let network = !matches!(scope, Some("none" | "rules"));
    let cache = (content.len() >= 64 * 1024)
        .then(cache_root)
        .and_then(|root| {
            storage::private_dir(&root).ok()?;
            Some(root.join(format!("v1-{rules}-{network}.json")))
        });
    // Hash the same bytes we parse. Atomic replacements with matching length
    // and coarse router mtimes must still invalidate the saved snapshot.
    if let Some(path) = &cache
        && let Ok(bytes) = fs::read(path)
        && let Ok(mut data) = serde_json::from_slice::<J>(&bytes)
        && data["hash"].as_u64() == Some(hash)
        && data["pid"] == pid
        && data["version"] == env!("CARGO_PKG_VERSION")
        && data["settings"].is_object()
    {
        return data["settings"].take();
    }
    let parsed = parse_conf(content);
    let valid = parsed.is_ok();
    let map = parsed.unwrap_or_default();
    let (transparent_proxy, dns_hijack) = effective_toggles(&map);
    let checks = health_check_config(&map).unwrap_or_default();
    let settings = json!({
        "socks_port": conf_u16(&map, "socks_port", 1080).to_string(),
        "http_port": conf_u16(&map, "http_port", 1087).to_string(),
        "active_node": conf_usize(&map, "active_node").unwrap_or(0),
        "node_count": node_count(&map),
        "sub_count": conf_seq(&map, "subscriptions").len(),
        "mode": conf_str(&map, "mode").unwrap_or_else(|| "tun".into()),
        "proxy_mode": conf_str(&map, "proxy_mode").unwrap_or_else(|| "rule".into()).to_ascii_lowercase(),
        "rules_revision": rules.then(|| route_trace::rules_revision(&map)),
        "network_revision": network.then(|| network_settings::revision(&map)),
        "ipv6_mode":conf_str(&map,"ipv6_mode").unwrap_or_else(||"compatibility".into()),
        "transparent_proxy": transparent_proxy,
        "dns_hijack": dns_hijack,
        "cn_ipset_direct": conf_bool(&map, "cn_ipset_direct", false),
        "health_check_enabled": checks.enabled,
        "auto_switch": checks.enabled && checks.auto_switch,
    });
    if valid && let Some(path) = cache {
        let record =
            json!({"hash":hash,"pid":pid,"version":env!("CARGO_PKG_VERSION"),"settings":settings});
        let _ = sockrocket_core::config::storage::atomic_write_private(
            &path,
            &record.to_string(),
            false,
        );
    }
    settings
}

fn current_health(mut health: J, pid: Option<u32>, hash: u64) -> J {
    if pid.is_none() || health["pid"].as_u64() != pid.map(u64::from) {
        return J::Null;
    }
    let observed = health
        .as_object_mut()
        .and_then(|obj| obj.remove("observed_config_hash"));
    if observed.as_ref().and_then(J::as_u64) != Some(hash)
        && health["config_apply"]["state"] == "applied"
    {
        health["config_apply"]["state"] = json!("pending");
    }
    health
}

pub(super) fn act_status(revision_scope: Option<&str>) -> J {
    let daemon = running_pid();
    let running = daemon.is_some();
    let pid = daemon.as_ref().map_or("", |(_, text)| text.trim());
    let content = fs::read_to_string(conf_path()).unwrap_or_default();
    let hash = sockrocket_core::config_content_hash(&content);
    let mut status = saved_settings(&content, hash, pid, revision_scope);
    let health = fs::read(crate::health_state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<J>(&bytes).ok())
        .unwrap_or(J::Null);
    status["health"] = current_health(health, daemon.as_ref().map(|(pid, _)| *pid), hash);
    status["running"] = json!(running);
    status["pid"] = json!(pid);
    status["lan_degraded"] = json!(sockrocket_dir().join(".lan_degraded").exists());
    status["device_identity_revision"] = json!(crate::device_identity::revision());
    status["ipv6_active"] = json!(network_settings::ipv6_active(
        running,
        status["transparent_proxy"] == true,
        status["ipv6_mode"] == "dual_stack"
    ));
    status["version"] = json!(version_string());
    status["watchdog"] = daemon
        .as_ref()
        .map_or(J::Null, |(pid, _)| crate::daemon_health::summary(*pid));
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_follows_process_and_observed_revision_without_leaking_hashes() {
        let sample =
            json!({"pid":42,"observed_config_hash":100,"config_apply":{"state":"applied"}});
        assert!(current_health(sample.clone(), Some(41), 100).is_null());
        let current = current_health(sample.clone(), Some(42), 100);
        assert_eq!(current["config_apply"]["state"], "applied");
        assert!(current.get("observed_config_hash").is_none());
        assert_eq!(
            current_health(sample.clone(), Some(42), 101)["config_apply"]["state"],
            "pending"
        );
        let mut rejected = sample;
        rejected["config_apply"]["state"] = json!("rejected");
        assert_eq!(
            current_health(rejected, Some(42), 101)["config_apply"]["state"],
            "rejected"
        );
    }
}
