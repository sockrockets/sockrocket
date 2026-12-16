use super::*;
use crate::config::model::{DeviceRuleGroup, PausedDeviceSources};
use crate::proxy::routing::with_client_source;
use crate::router::rule_mode_with_bindings;

fn rule(kind: &str, pattern: &str, target: &str) -> RoutingRule {
    crate::make_typed_rule(kind, pattern, target, "Media").unwrap()
}

fn large_group() -> Vec<RoutingRule> {
    (0..2048)
        .map(|i| {
            let kind = if i % 2 == 0 {
                "domain"
            } else {
                "domain-suffix"
            };
            rule(kind, &format!("site{i}.invalid"), "reject")
        })
        .collect()
}

#[tokio::test]
async fn mixed_domain_rules_follow_linear_trace_order() {
    let mut rules = large_group();
    rules.extend([
        rule("domain-keyword", "deny", "reject"),
        rule("domain-pattern", "*.media.invalid", "direct"),
        rule("domain-set", "one.invalid|+.set.invalid", "reject"),
        rule("dst-port", "8080", "reject"),
        rule("domain-suffix", "invalid", "proxy"),
        rule("domain", "late.invalid", "reject"),
        rule("domain", "site2047.invalid", "direct"),
    ]);
    rules.last_mut().unwrap().priority = 1;
    let router = Router::new(RuleSet::from_config(&rules));
    for host in [
        "SITE2047.INVALID.",
        "sub.site2047.invalid",
        "sub.site2046.invalid",
        "notsite2047.invalid",
        "deny.media.invalid",
        "api.media.invalid",
        "one.invalid",
        "sub.one.invalid",
        "a.b.set.invalid",
        "late.invalid",
        "no.match",
    ] {
        // At 443 only domain rules are eligible. At 8080 a port rule
        // must beat later domain matches without hiding earlier ones.
        for port in [443, 8080] {
            let trace = router.trace_route(host, port, None, None, false).await;
            assert_eq!(router.route(host, port), trace.action, "{host}:{port}");
            assert_eq!(
                router.route_resolving(host, port).await,
                trace.action,
                "{host}:{port}"
            );
            if port == 443 {
                let expected = trace.matched_rule.map(|_| trace.action);
                assert_eq!(router.route_domain_only(host), expected, "{host}");
            }
        }
    }
}

#[tokio::test]
async fn shared_domain_matches_respect_device_overrides_and_pause() {
    let mut rules = large_group();
    let mut exception = rule("domain", "tv.site2047.invalid", "proxy");
    exception.source = "192.0.2.2/32".into();
    rules.push(exception);
    let link = |source: &str, target: &str| DeviceRuleGroup {
        group: "Media".into(),
        source: source.into(),
        target: target.into(),
        priority: 0,
    };
    let links = [
        link("", "direct"),
        link("192.0.2.0/24", "reject"),
        link("192.0.2.1/32", "group:Home"),
    ];
    let paused = PausedDeviceSources::try_from(vec!["192.0.2.3".into()]).unwrap();
    let router =
        Router::new(rule_mode_with_bindings(&rules, &links, true).with_paused_devices(&paused));
    let host = "tv.site2047.invalid";
    for (ip, want) in [
        ("192.0.2.1", RouteAction::Group("Home".into())),
        ("192.0.2.2", RouteAction::Proxy),
        ("192.0.2.3", RouteAction::Direct),
        ("192.0.2.4", RouteAction::Reject),
        ("198.51.100.1", RouteAction::Direct),
    ] {
        let source = Some(ip.parse().unwrap());
        let trace = router.trace_route(host, 443, source, None, false).await;
        assert_eq!(trace.action, want, "{ip}");
        with_client_source(source, async {
            assert_eq!(router.route(host, 443), want, "{ip}");
            assert_eq!(router.route_resolving(host, 443).await, want, "{ip}");
            assert_eq!(router.route_domain_only(host), Some(want), "{ip}");
        })
        .await;
    }
}

#[test]
fn indexed_networks_match_linear_order_across_families_and_scopes() {
    let mut rules = large_group();
    for (pattern, source) in [
        ("10.0.0.1/8", "192.0.2.1"),
        ("10.1.2.3/32", ""),
        ("10.1.0.0/16", ""),
        ("10.0.0.0/8", ""),
        ("2001:db8:1::/48", ""),
        ("2001:db8::/32", ""),
        ("2001:db8:2::1/128", ""),
        ("::/0", ""),
        ("0.0.0.0/0", ""),
    ] {
        let mut entry = rule("ip-cidr", pattern, "direct");
        entry.source = source.into();
        // Raw configs may have host bits set, unlike normalized imports.
        entry.pattern = pattern.into();
        rules.push(entry);
    }
    let router = Router::new(RuleSet::from_config(&rules));
    let ips = [
        "10.1.2.3",
        "10.1.2.4",
        "10.9.0.1",
        "203.0.113.7",
        "2001:db8:1::3",
        "2001:db8:2::1",
        "2001:db9::1",
        "::1",
    ]
    .map(|s| s.parse().unwrap());
    for source in [None, Some("192.0.2.1".parse().unwrap())] {
        for answers in ips.chunks(1).chain(ips.chunks(3)) {
            let host = "other.invalid";
            let expected = router
                .rules
                .entries_for(source, false)
                .find(|entry| {
                    source_matches(entry.source, source)
                        && answers
                            .iter()
                            .any(|&ip| router.rule_matches(entry.rule, host, Some(ip), 443))
                })
                .unwrap();
            let actual = router
                .first_match(host, 443, source, Lookup::Addresses(answers))
                .unwrap();
            assert_eq!(
                actual.config_index, expected.config_index,
                "{source:?} {answers:?}"
            );
        }
    }
}

#[test]
fn unrelated_prefixes_do_not_trigger_a_full_scan() {
    let mut set = RuleSet::new();
    for i in 0..4096 {
        set.add_rule(
            MatchRule::DomainSuffix(format!(".site{i}.example")),
            RouteAction::Reject,
        );
        set.add_rule(
            MatchRule::IpCidr {
                addr: Ipv4Addr::from(0x0a00_0000 + i).into(),
                prefix_len: 32,
            },
            RouteAction::Direct,
        );
    }
    let index = RuleIndex::new(&set.rules);
    let ips = ["192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap()];
    let checks = std::cell::Cell::new(0);
    let hit = index.first(
        &set.rules,
        0..set.rules.len(),
        "unrelated.example",
        Lookup::Addresses(&ips),
        &|_, _| {
            checks.set(checks.get() + 1);
            false
        },
    );
    assert!(hit.is_none());
    // Disjoint keys have no terminal ancestors. Check at most one
    // predecessor for the name and one per address.
    assert!(checks.get() <= 1 + ips.len());
}

/// cargo test -p sockrocket-core --release --lib routing_index_benchmark -- --ignored --nocapture
#[test]
#[ignore = "manual uncached lookup benchmark"]
fn routing_index_benchmark() {
    use std::hint::black_box;
    use std::time::Instant;

    for n in [128, 4096, 32768] {
        let mut set = RuleSet::new();
        for i in 0..n {
            let selector = if i % 2 == 0 {
                MatchRule::Domain(format!("site{i}.example.net"))
            } else {
                MatchRule::DomainSuffix(format!(".site{i}.example.net"))
            };
            set.add_rule(selector, RouteAction::Direct);
        }
        let start = Instant::now();
        let router = Router::new(set);
        eprintln!("{n} rules, build {:?}", start.elapsed());
        let linear = |host: &str| {
            let lower = host.to_lowercase();
            router
                .rules
                .entries_for(None, false)
                .find(|entry| {
                    source_matches(entry.source, None) && entry.rule.matches_domain(&lower)
                })
                .map(|entry| entry.action.clone())
        };
        let indexed = |host: &str| router.route_domain_only(host);
        for case in ["miss", "hit"] {
            // Interleave exact names and subdomains throughout the list.
            let queries: Vec<_> = (0..512)
                .map(|i| {
                    let site = i * 7919 % n;
                    match case {
                        "miss" => format!("missing{site}.example.net"),
                        _ if site % 2 == 0 => format!("site{site}.example.net"),
                        _ => format!("sub.site{site}.example.net"),
                    }
                })
                .collect();
            for host in &queries {
                assert_eq!(linear(host), indexed(host));
            }
            let measure = |lookup: &dyn Fn(&str) -> Option<RouteAction>, count| {
                let start = Instant::now();
                for host in queries.iter().cycle().take(count) {
                    black_box(lookup(black_box(host)));
                }
                start.elapsed() / count as u32
            };
            let before = measure(&linear, 33_554_432 / n);
            let after = measure(&indexed, 131_072);
            eprintln!("{case}: linear {before:?}, indexed {after:?}");
        }
    }
}
