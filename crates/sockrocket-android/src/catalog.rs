//! Local Android catalog. The runtime serializes mutations and publishes a new
//! snapshot only after the candidate configuration has been saved.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Result, anyhow, bail, ensure};
use sockrocket_core::config::{
    dedup::{refresh_with_dns_migrations, subscription_sources},
    storage::{MutationGuard, SubscriptionRefreshSnapshot, atomic_write_private},
    subscription::{
        MAX_SUBSCRIPTION_BYTES, fetch_subscription_report, subscription_entry_count,
        validate_subscription_url,
    },
};
use sockrocket_core::{
    AppConfig, Node, ProxyProtocol, Subscription, create_outbound_unwarmed, node_fingerprint,
    node_public_id, normalize_node_names, parse_subscription_content, remove_subscription_nodes,
};

fn read_config(path: &Path) -> Result<Option<AppConfig>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("无法读取本地配置"),
    };
    AppConfig::from_yaml_str(&text)
        .map(Some)
        .map_err(|_| anyhow!("本地配置格式无效"))
}

pub fn load(path: &Path) -> Result<AppConfig> {
    let mut config = match read_config(path) {
        Ok(Some(config)) => config,
        other => match read_config(&path.with_extension("yaml.bak")) {
            Ok(Some(backup)) => backup,
            Ok(None) if matches!(other, Ok(None)) => AppConfig::default(),
            _ => bail!("本地配置和备份均无法读取，原文件已保留"),
        },
    };
    config.active_node = config.active_node.filter(|&i| i < config.nodes.len());
    Ok(config)
}

pub fn save(path: &Path, config: &AppConfig) -> Result<()> {
    let write = || -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _guard = MutationGuard::acquire(path)?;
        // A damaged primary must never replace the last working backup.
        let backup_existing = match read_config(path) {
            Ok(Some(_)) => true,
            Ok(None) => {
                read_config(&path.with_extension("yaml.bak"))?;
                false
            }
            Err(_) => {
                ensure!(
                    read_config(&path.with_extension("yaml.bak"))?.is_some(),
                    "无可用备份"
                );
                false
            }
        };
        atomic_write_private(path, &serde_yaml::to_string(config)?, backup_existing)
    };
    write().map_err(|_| anyhow!("配置保存失败，请检查设备存储空间和配置文件"))
}

/// Never include a parser error, the source URL or credentials in the status.
fn prepare(nodes: &mut Vec<Node>) -> Result<usize> {
    let before = nodes.len();
    normalize_node_names(nodes);
    nodes.retain_mut(|node| {
        if node.server.trim().is_empty() || node.port == 0 {
            return false;
        }
        if node.name.is_empty() {
            node.name.clone_from(&node.server);
        }
        match &node.protocol {
            ProxyProtocol::Trojan { password, .. } if password.is_empty() => false,
            ProxyProtocol::Shadowsocks {
                password, cipher, ..
            } if password.is_empty()
                && !cipher.eq_ignore_ascii_case("none")
                && !cipher.eq_ignore_ascii_case("plain") =>
            {
                false
            }
            _ => create_outbound_unwarmed(node).is_ok(),
        }
    });
    ensure!(!nodes.is_empty(), "没有可用节点，请检查格式或协议");
    Ok(before - nodes.len())
}

// The core's source merger uses this marker to keep a manual copy when its
// final subscription disappears, without duplicating the visible endpoint.
fn keep_manual(node: &mut Node) {
    node.extra.insert("manual_copy".into(), "true".into());
}

pub fn import_text(config: &mut AppConfig, text: &str) -> Result<String> {
    ensure!(
        text.len() <= MAX_SUBSCRIPTION_BYTES,
        "导入内容不能超过 8 MiB"
    );
    let text = text.trim_start_matches('\u{feff}').trim();
    ensure!(!text.is_empty(), "导入内容为空");
    if text
        .get(..4)
        .is_some_and(|s| s.eq_ignore_ascii_case("http"))
        && validate_subscription_url(text).is_ok()
    {
        bail!("请使用订阅入口导入链接");
    }
    let mut incoming = parse_subscription_content(text, "auto")
        .map_err(|_| anyhow!("无法解析节点，请检查链接或配置格式"))?;
    prepare(&mut incoming)?;
    let skipped = subscription_entry_count(text).saturating_sub(incoming.len());
    let previous = config.nodes.len();
    let mut seen = HashMap::new();
    let mut names = HashSet::new();
    let mut suffixes = HashMap::new();
    for (index, node) in config.nodes.iter().enumerate() {
        seen.entry(node_fingerprint(node)).or_insert(index);
        names.insert(node.name.clone());
    }
    let mut duplicates = 0;
    for mut node in incoming {
        let key = node_fingerprint(&node);
        if let Some(&index) = seen.get(&key) {
            let saved = &mut config.nodes[index];
            if !subscription_sources(saved).is_empty() {
                keep_manual(saved);
            }
            duplicates += 1;
            continue;
        }
        if !names.insert(node.name.clone()) {
            let next = suffixes.entry(node.name.clone()).or_insert(2usize);
            loop {
                let name = format!("{} #{}", node.name, next);
                *next += 1;
                if names.insert(name.clone()) {
                    node.name = name;
                    break;
                }
            }
        }
        seen.insert(key, config.nodes.len());
        config.nodes.push(node);
    }
    if previous == 0 {
        config.active_node = Some(0);
    }
    let added = config.nodes.len() - previous;
    Ok(format!(
        "新增 {added} 个节点，重复 {duplicates} 个，跳过 {skipped} 个"
    ))
}

pub struct Downloaded {
    source: Subscription,
    nodes: Vec<Node>,
    skipped: usize,
}

fn source(url: &str) -> Subscription {
    Subscription {
        name: String::new(),
        url: url.to_owned(),
        format: "auto".into(),
        last_updated: None,
        refresh_interval_hours: 24,
        refresh_revision: String::new(),
    }
}

pub async fn download(url: &str) -> Result<Downloaded> {
    let url = url.trim();
    validate_subscription_url(url).map_err(|_| anyhow!("请输入有效的 HTTP 或 HTTPS 订阅链接"))?;
    let source = source(url);
    let report = fetch_subscription_report(&source)
        .await
        .map_err(|_| anyhow!("订阅获取失败，请检查网络、地址和订阅有效期"))?;
    Ok(Downloaded {
        source,
        nodes: report.nodes,
        skipped: report.skipped_entries,
    })
}

pub fn apply_subscription(config: &mut AppConfig, downloaded: Downloaded) -> Result<String> {
    let Downloaded {
        mut source,
        mut nodes,
        skipped,
    } = downloaded;
    let skipped = skipped + prepare(&mut nodes)?;
    let first = config.nodes.is_empty();
    let selected = config.active_node;
    let url = source.url.clone();
    let snapshot = SubscriptionRefreshSnapshot {
        url: url.clone(),
        revision: source.refresh_revision.clone(),
        skipped_entries: skipped,
    };
    let fresh = nodes.len();
    snapshot.retain_unparsed_nodes(&config.nodes, &mut nodes);
    let retained = nodes.len() - fresh;

    if !config.subscriptions.iter().any(|s| s.url == url) {
        let mut id = config.subscriptions.len() + 1;
        loop {
            source.name = format!("订阅 {id}");
            if !config.subscriptions.iter().any(|s| s.name == source.name) {
                break;
            }
            id += 1;
        }
        config.subscriptions.push(source);
    }
    // The shared merger preserves manual rows and other source memberships,
    // remaps DNS / transport changes and rotates the refresh revision.
    refresh_with_dns_migrations(config, vec![(url, nodes)])
        .ok_or_else(|| anyhow!("订阅已失效，请重新导入"))?;
    config.active_node = if first {
        Some(0)
    } else {
        selected.and(config.active_node)
    };
    Ok(format!(
        "订阅更新成功，解析 {fresh} 个，跳过 {skipped} 个，保留旧节点 {retained} 个"
    ))
}

pub fn remove_subscription(config: &mut AppConfig, index: usize) -> Result<()> {
    let url = config
        .subscriptions
        .get(index)
        .ok_or_else(|| anyhow!("订阅不存在"))?
        .url
        .clone();
    for node in &mut config.nodes {
        let sources = subscription_sources(node);
        if sources.len() == 1 && sources.contains(&url) {
            keep_manual(node);
        }
    }
    let selected = config.active_node;
    remove_subscription_nodes(config, &url);
    // No rows were removed. Preserve even a specific alias of an endpoint.
    config.active_node = selected;
    Ok(())
}

pub fn remove_node(config: &mut AppConfig, index: usize) -> Result<()> {
    let node = config
        .nodes
        .get(index)
        .ok_or_else(|| anyhow!("节点不存在"))?;
    let key = node_fingerprint(node);
    if !config
        .nodes
        .iter()
        .enumerate()
        .any(|(i, n)| i != index && node_fingerprint(n) == key)
    {
        let target = format!("node:{}", node_public_id(&key));
        let bound = config.rules.iter().any(|r| r.target == target)
            || config.device_rule_groups.iter().any(|r| r.target == target)
            || config.remote_rules.iter().any(|r| r.target == target)
            || config
                .groups
                .iter()
                .any(|g| g.members.contains(&key) || g.current.as_ref() == Some(&key));
        ensure!(!bound, "此节点仍被规则或代理组引用，请先解除关联");
    }
    config.nodes.remove(index);
    config.active_node = config
        .active_node
        .and_then(|active| (active != index).then_some(active - usize::from(active > index)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sockrocket_core::config::{
        dedup::tag_subscription_nodes, storage::new_subscription_revision,
    };
    use sockrocket_core::{GroupType, ProxyGroupConfig, RoutingRule};

    const ONE: &str = "trojan://fixture@one.invalid:443#One";
    const TWO: &str = "trojan://fixture@two.invalid:443#Two";
    const URL: &str = "https://example.invalid/sub?token=private-token";
    const OTHER: &str = "https://example.invalid/second";

    fn report(url: &str, uris: &[&str]) -> Downloaded {
        let mut nodes: Vec<_> = uris
            .iter()
            .map(|uri| sockrocket_core::parse_proxy_uri(uri).unwrap())
            .collect();
        tag_subscription_nodes(&mut nodes, url);
        Downloaded {
            source: source(url),
            nodes,
            skipped: 0,
        }
    }

    #[test]
    fn mixed_local_import_is_additive_and_redacted() {
        let mut config = AppConfig::default();
        let text = format!(
            "\u{feff}{ONE}\r\nunsupported://private-token\n{ONE}\n{}",
            TWO.replace("#Two", "#One")
        );
        let summary = import_text(&mut config, &text).unwrap();
        assert!(
            summary.contains("新增 2") && summary.contains("重复 1") && summary.contains("跳过 1")
        );
        assert!(!summary.contains("private-token"));
        assert_eq!(config.nodes[1].name, "One #2");
        config.active_node = Some(1);
        import_text(&mut config, &text).unwrap();
        assert_eq!(config.nodes.len(), 2);
        assert_eq!(config.active_node, Some(1));
        for bad in [
            URL,
            "invalid://private-token",
            "",
            &"x".repeat(MAX_SUBSCRIPTION_BYTES + 1),
        ] {
            let error = import_text(&mut config, bad).unwrap_err();
            assert!(!format!("{error:#}").contains("private-token"));
        }
        assert!(config.subscriptions.is_empty());
        assert_eq!(config.nodes.len(), 2);
    }

    #[test]
    fn refresh_replaces_only_its_own_nodes_and_preserves_manual_copy() {
        let mut config = AppConfig::default();
        apply_subscription(&mut config, report(URL, &[ONE, TWO])).unwrap();
        let revision = config.subscriptions[0].refresh_revision.clone();
        import_text(&mut config, ONE).unwrap();
        let summary = apply_subscription(&mut config, report(URL, &[TWO])).unwrap();
        assert!(!summary.contains("private-token"));
        assert_eq!(config.subscriptions.len(), 1);
        assert_ne!(config.subscriptions[0].refresh_revision, revision);
        assert_eq!(config.nodes.len(), 2);
        assert_eq!(config.active_node, Some(1));
        assert!(subscription_sources(&config.nodes[1]).is_empty());
        apply_subscription(&mut config, report(URL, &[TWO])).unwrap();
        assert_eq!(config.nodes.len(), 2);
    }

    #[test]
    fn partial_and_empty_refresh_preserve_unmatched_nodes() {
        let mut config = AppConfig::default();
        apply_subscription(&mut config, report(URL, &[ONE, TWO])).unwrap();
        let before = serde_yaml::to_string(&config).unwrap();
        assert!(apply_subscription(&mut config, report(URL, &[])).is_err());
        assert_eq!(serde_yaml::to_string(&config).unwrap(), before);
        let mut incomplete = report(URL, &[TWO]);
        incomplete.skipped = 1;
        apply_subscription(&mut config, incomplete).unwrap();
        assert_eq!(config.nodes.len(), 2);
        assert_eq!(config.nodes[config.active_node.unwrap()].name, "One");
        apply_subscription(&mut config, report(URL, &[TWO])).unwrap();
        assert_eq!(config.nodes.len(), 1);
        assert_eq!(config.active_node, None);
    }

    #[test]
    fn removing_a_source_keeps_nodes_and_erases_its_private_url() {
        let mut config = AppConfig::default();
        apply_subscription(&mut config, report(URL, &[ONE, TWO])).unwrap();
        apply_subscription(&mut config, report(OTHER, &[TWO])).unwrap();
        assert_eq!(subscription_sources(&config.nodes[0]).len(), 2);
        remove_subscription(&mut config, 0).unwrap();
        assert_eq!(config.nodes.len(), 2);
        assert_eq!(config.active_node, Some(1));
        assert!(subscription_sources(&config.nodes[0]).contains(OTHER));
        assert!(
            !serde_yaml::to_string(&config)
                .unwrap()
                .contains("private-token")
        );
        remove_node(&mut config, 0).unwrap();
        assert_eq!(config.active_node, Some(0));
        remove_node(&mut config, 0).unwrap();
        assert_eq!(config.active_node, None);
        assert!(remove_node(&mut config, 0).is_err());
    }

    #[test]
    fn subscription_dns_changes_remap_rule_and_group_references() {
        let mut config = AppConfig::default();
        apply_subscription(&mut config, report(URL, &[ONE])).unwrap();
        let old = node_fingerprint(&config.nodes[0]);
        config.groups.push(ProxyGroupConfig {
            name: "test".into(),
            gtype: GroupType::Select,
            members: vec![old.clone()],
            current: Some(old.clone()),
        });
        config.rules.push(RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: String::new(),
            rule_type: "domain".into(),
            pattern: "example.invalid".into(),
            target: format!("node:{}", node_public_id(&old)),
            enabled: true,
            priority: 0,
        });
        let mut changed = report(URL, &[ONE]);
        changed.nodes[0].extra.insert(
            sockrocket_core::config::server_dns::KEY.into(),
            r#"{"servers":["1.1.1.1:53"],"bootstrap":[]}"#.into(),
        );
        apply_subscription(&mut config, changed).unwrap();
        let new = node_fingerprint(&config.nodes[0]);
        assert_ne!(old, new);
        assert_eq!(config.groups[0].current.as_ref(), Some(&new));
        assert_eq!(config.groups[0].members, [new.as_str()]);
        assert_eq!(
            config.rules[0].target,
            format!("node:{}", node_public_id(&new))
        );
        assert!(remove_node(&mut config, 0).is_err());
    }

    #[test]
    fn damaged_primary_cannot_replace_valid_private_backup() {
        let dir = std::env::temp_dir().join(format!("sr-catalog-{}", new_subscription_revision()));
        let path = dir.join("config.yaml");
        let backup = path.with_extension("yaml.bak");
        let mut config = load(&path).unwrap();
        import_text(&mut config, ONE).unwrap();
        save(&path, &config).unwrap();
        import_text(&mut config, TWO).unwrap();
        save(&path, &config).unwrap();
        #[cfg(unix)]
        for candidate in [&path, &backup] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(candidate).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let saved = fs::read(&backup).unwrap();
        fs::write(&path, "invalid: [").unwrap();
        assert_eq!(load(&path).unwrap().nodes.len(), 1);
        save(&path, &config).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), saved);
        fs::write(&path, "invalid: [").unwrap();
        fs::write(&backup, "invalid: [").unwrap();
        assert!(load(&path).is_err());
        assert!(save(&path, &AppConfig::default()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "invalid: [");
        fs::remove_dir_all(dir).unwrap();
    }
}
