//! Catalog operations shared by the desktop node and subscription views.
use sockrocket_core::config::dedup::subscription_sources;
use sockrocket_core::{Node, Subscription, node_fingerprint};
use std::collections::{HashMap, HashSet};

/// A LAN session authorizes only the exact endpoints and aliases selected at
/// startup. Unchecking the last checkbox must never publish the whole catalog.
pub fn shared_nodes(nodes: &[Node], scope: &HashSet<(String, String)>) -> Vec<Node> {
    if scope.is_empty() {
        return Vec::new();
    }
    nodes
        .iter()
        .filter(|node| scope.contains(&(node_fingerprint(node), node.name.clone())))
        .cloned()
        .collect()
}

/// Remove in one pass, keeping both the selected row and live endpoint when
/// they survive. They need not be the same node.
pub fn remove_checked(
    nodes: &mut Vec<Node>,
    checked: &HashSet<usize>,
    selected: &mut Option<usize>,
    active: &mut Option<usize>,
) {
    let remap = |index: usize| {
        (index < nodes.len() && !checked.contains(&index))
            .then(|| index - checked.iter().filter(|&&i| i < index).count())
    };
    *selected = selected.and_then(remap);
    *active = active.and_then(remap);
    let mut index = 0;
    nodes.retain(|_| {
        let keep = !checked.contains(&index);
        index += 1;
        keep
    });
}

/// Membership can have multiple sources. Parse each node only once per list.
pub fn subscription_counts(nodes: &[Node]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for source in nodes.iter().flat_map(subscription_sources) {
        *counts.entry(source).or_default() += 1;
    }
    counts
}

/// Some older configurations used a raw URL as an auto-generated name.
pub fn subscription_name(sub: &Subscription, index: usize) -> String {
    if sub.name.trim().is_empty() || sub.name.contains("://") || sub.name == sub.url {
        format!("{} {}", crate::i18n::t("nav.subscriptions"), index + 1)
    } else {
        sub.name.clone()
    }
}

/// Even a URL prefix can contain a token, userinfo or a private hostname.
/// Only return known constants; the complete URL remains available via Copy.
pub fn subscription_label(url: &str) -> &'static str {
    match url.trim().split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("https") => "https://••••",
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") => "http://••••",
        _ => "••••",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sockrocket_core::config::dedup::tag_subscription_nodes;
    use sockrocket_core::{ProxyProtocol, dedup_nodes};

    fn node(name: &str) -> Node {
        Node {
            name: name.into(),
            server: "example.invalid".into(),
            port: 443,
            protocol: ProxyProtocol::Trojan {
                password: "test".into(),
                udp: false,
            },
            transport: None,
            latency_ms: None,
            tags: vec![],
            extra: Default::default(),
        }
    }

    #[test]
    fn share_scope_excludes_aliases_additions_and_rotated_credentials() {
        let mut nodes = vec![node("A"), node("B")];
        let scope = HashSet::from([(node_fingerprint(&nodes[1]), "B".into())]);
        nodes.push(node("C"));
        nodes.swap(0, 1);
        nodes[0].latency_ms = Some(100);
        let shared = shared_nodes(&nodes, &scope);
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].name, "B");
        nodes[0].port += 1;
        assert!(shared_nodes(&nodes, &scope).is_empty());
        assert!(shared_nodes(&nodes, &HashSet::new()).is_empty());
    }

    #[test]
    fn removing_checked_rows_keeps_distinct_selection_and_live_index() {
        let mut nodes = vec![node("A"), node("B"), node("C"), node("D")];
        let (mut selected, mut active) = (Some(3), Some(1));
        remove_checked(
            &mut nodes,
            &HashSet::from([0, 2, 50]),
            &mut selected,
            &mut active,
        );
        assert_eq!((selected, active), (Some(1), Some(0)));
        assert_eq!(nodes[0].name, "B");
        assert_eq!(nodes[1].name, "D");
        remove_checked(&mut nodes, &HashSet::from([0]), &mut selected, &mut active);
        assert_eq!((selected, active), (Some(0), None));
    }

    #[test]
    fn shared_endpoint_counts_for_each_provider_once() {
        let mut nodes = vec![node("A"), node("A")];
        tag_subscription_nodes(&mut nodes[..1], "provider-a");
        tag_subscription_nodes(&mut nodes[1..], "provider-b");
        dedup_nodes(&mut nodes);
        assert_eq!(nodes.len(), 1);
        let counts = subscription_counts(&nodes);
        assert_eq!(counts["provider-a"], 1);
        assert_eq!(counts["provider-b"], 1);
    }

    #[test]
    fn labels_never_echo_url_content() {
        assert_eq!(
            subscription_label("https://name:secret@server.invalid/private?token=xyz#abc"),
            "https://••••"
        );
        assert_eq!(subscription_label("HTTP://token.invalid"), "http://••••");
        assert_eq!(subscription_label("legacy-private-value"), "••••");
        let mut sub: Subscription = serde_yaml::from_str(
            "name: https://example.invalid/?secret
url: https://example.invalid/?secret",
        )
        .unwrap();
        assert!(!subscription_name(&sub, 0).contains("secret"));
        sub.name = "Provider".into();
        assert_eq!(subscription_name(&sub, 0), "Provider");
    }
}
