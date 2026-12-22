//! Additive desktop imports. File I/O, parsing, validation and deduplication
//! run together on a worker. Only additions are handed back to the GUI.
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;

use sockrocket_core::config::subscription::{
    MAX_SUBSCRIPTION_BYTES, parse_subscription_content, subscription_entry_count,
    validate_subscription_url,
};
use sockrocket_core::{
    Node, ProxyProtocol, create_outbound_unwarmed, node_fingerprint, normalize_node_names,
};

pub enum Source {
    File(PathBuf),
    Text(String),
}

/// Neither parser errors nor paths should be echoed to the UI. Both can
/// contain credentials, so only return categories and aggregate counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportError {
    Unreadable,
    TooLarge,
    InvalidEncoding,
    Empty,
    SubscriptionUrl,
    NoUsableNodes,
}

pub struct Additions {
    pub nodes: Vec<Node>,
    pub duplicates: usize,
    pub skipped: usize,
}

impl Source {
    fn read(self) -> Result<String, ImportError> {
        match self {
            Self::Text(text) if text.len() > MAX_SUBSCRIPTION_BYTES => Err(ImportError::TooLarge),
            Self::Text(text) => Ok(text),
            Self::File(path) => {
                let meta = path.metadata().map_err(|_| ImportError::Unreadable)?;
                if !meta.is_file() {
                    return Err(ImportError::Unreadable);
                }
                if meta.len() > MAX_SUBSCRIPTION_BYTES as u64 {
                    return Err(ImportError::TooLarge);
                }
                let mut bytes = Vec::with_capacity(meta.len() as usize);
                // The file can grow between stat and read.
                std::fs::File::open(path)
                    .and_then(|f| {
                        f.take(MAX_SUBSCRIPTION_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map_err(|_| ImportError::Unreadable)?;
                if bytes.len() > MAX_SUBSCRIPTION_BYTES {
                    return Err(ImportError::TooLarge);
                }
                String::from_utf8(bytes).map_err(|_| ImportError::InvalidEncoding)
            }
        }
    }
}

fn usable(node: &Node) -> bool {
    if node.server.trim().is_empty() || node.port == 0 {
        return false;
    }
    match &node.protocol {
        ProxyProtocol::Shadowsocks {
            password, cipher, ..
        } if password.is_empty()
            && !cipher.eq_ignore_ascii_case("none")
            && !cipher.eq_ignore_ascii_case("plain") =>
        {
            false
        }
        ProxyProtocol::Trojan { password, .. } if password.is_empty() => false,
        // Validate without opening connections or filling any warm pools.
        _ => create_outbound_unwarmed(node).is_ok(),
    }
}

/// Only a single validated URL can populate the subscription form.
/// Avoid parsing a large YAML, JSON or Base64 payload as a URL in the GUI.
pub fn subscription_url(text: &str) -> Option<&str> {
    if text.len() > MAX_SUBSCRIPTION_BYTES {
        return None;
    }
    let text = text.trim_start_matches('\u{feff}').trim();
    if !text.get(..4)?.eq_ignore_ascii_case("http") {
        return None;
    }
    validate_subscription_url(text).ok().map(|_| text)
}

pub fn prepare(source: Source, saved: &[Node]) -> Result<Additions, ImportError> {
    let text = source.read()?;
    let content = text.trim_start_matches('\u{feff}').trim();
    if content.is_empty() {
        return Err(ImportError::Empty);
    }
    if subscription_url(content).is_some() {
        // A local import must never silently fetch URLs or save a subscription.
        return Err(ImportError::SubscriptionUrl);
    }
    let mut parsed =
        parse_subscription_content(content, "auto").map_err(|_| ImportError::NoUsableNodes)?;
    normalize_node_names(&mut parsed);
    let mut skipped = subscription_entry_count(content).saturating_sub(parsed.len());
    let mut duplicates = 0;
    // Do not dedup the existing catalog: that could remove previously saved
    // aliases or move indices used by an active connection and group tests.
    let mut seen: HashSet<_> = saved.iter().map(node_fingerprint).collect();
    let mut names: HashSet<_> = saved.iter().map(|node| node.name.clone()).collect();
    let mut suffixes = HashMap::new();
    let mut nodes = Vec::new();
    for mut node in parsed {
        let fingerprint = node_fingerprint(&node);
        if seen.contains(&fingerprint) {
            duplicates += 1;
            continue;
        }
        if !usable(&node) {
            skipped += 1;
            continue;
        }
        seen.insert(fingerprint);
        if node.name.is_empty() {
            node.name.clone_from(&node.server);
        }
        if !names.insert(node.name.clone()) {
            let next = suffixes.entry(node.name.clone()).or_insert(2usize);
            loop {
                let candidate = format!("{} #{}", node.name, next);
                *next += 1;
                if names.insert(candidate.clone()) {
                    node.name = candidate;
                    break;
                }
            }
        }
        nodes.push(node);
    }
    if nodes.is_empty() && duplicates == 0 {
        return Err(ImportError::NoUsableNodes);
    }
    Ok(Additions {
        nodes,
        duplicates,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "trojan://test@one.invalid:443#My%20Node";

    #[test]
    fn mixed_paste_skips_invalid_rows_and_does_not_displace_existing_entries() {
        let mut saved = prepare(Source::Text(URI.into()), &[]).unwrap().nodes;
        saved[0].tags.push("retained".into());
        let text = format!(
            "# comment\r\n{URI}\r\nunsupported://bad\r\n\
             trojan://test@two.invalid:443#My%20Node\r\n\
             trojan://test@two.invalid:443#Alias\r\n\
             trojan://test@three.invalid:443#My%20Node"
        );
        let additions = prepare(Source::Text(text.clone()), &saved).unwrap();
        assert_eq!(additions.duplicates, 2);
        assert_eq!(additions.skipped, 1);
        assert_eq!(additions.nodes.len(), 2);
        assert_eq!(additions.nodes[0].name, "My Node #2");
        assert_eq!(additions.nodes[1].name, "My Node #3");
        saved.extend(additions.nodes);
        let again = prepare(Source::Text(text), &saved).unwrap();
        assert!(again.nodes.is_empty());
        assert_eq!(again.duplicates, 4);
        assert_eq!(saved[0].tags, ["retained"]);
    }

    #[test]
    fn supported_documents_import_only_nodes() {
        let fixtures = [
            "\u{feff}proxies:\n  - {name: test, type: ss, server: fixture.invalid, port: 8388, cipher: aes-128-gcm, password: test}\nrules: [MATCH]",
            r#"{"outbounds":[{"type":"shadowsocks","tag":"test","server":"fixture.invalid","server_port":8388,"method":"aes-128-gcm","password":"test"},{"type":"direct"}]}"#,
            "[Proxy]\ntest = ss, fixture.invalid, 8388, password=test, method=aes-128-gcm\n[Rule]\nFINAL,DIRECT",
        ];
        for text in fixtures {
            let result = prepare(Source::Text(text.to_owned()), &[]).unwrap();
            assert_eq!(result.nodes.len(), 1);
            assert_eq!(result.nodes[0].server, "fixture.invalid");
            assert_eq!(result.skipped, 0);
            let encoded = sockrocket_core::export_v2ray_base64(&result.nodes);
            assert_eq!(prepare(Source::Text(encoded), &[]).unwrap().nodes.len(), 1);
        }
    }

    #[test]
    fn only_a_single_url_is_eligible_for_the_subscription_form() {
        let url = "HTTPS://example.invalid/private";
        let text = format!("\u{feff}  {url}\r\n");
        assert_eq!(subscription_url(&text), Some(url));
        assert!(subscription_url(&format!("{url}\n{URI}")).is_none());
        assert!(subscription_url("http://").is_none());
        assert!(subscription_url("节点名称").is_none());
    }

    #[test]
    fn invalid_or_remote_content_never_becomes_a_local_import() {
        for (content, error) in [
            ("", ImportError::Empty),
            (
                "https://example.invalid/private?token=secret",
                ImportError::SubscriptionUrl,
            ),
            (
                "[Proxy]\ninvalid = bogus, secret",
                ImportError::NoUsableNodes,
            ),
            (
                "trojan://test@one.invalid:0#bad",
                ImportError::NoUsableNodes,
            ),
        ] {
            assert_eq!(
                prepare(Source::Text(content.into()), &[]).err(),
                Some(error)
            );
        }
        let too_large = "x".repeat(MAX_SUBSCRIPTION_BYTES + 1);
        assert_eq!(
            prepare(Source::Text(too_large), &[]).err(),
            Some(ImportError::TooLarge)
        );
    }

    #[test]
    fn file_import_checks_type_encoding_and_byte_limit() {
        let dir = std::env::temp_dir().join(format!(
            "sockrocket-local-import-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(
            prepare(Source::File(dir.clone()), &[]).err(),
            Some(ImportError::Unreadable)
        );
        let path = dir.join("节点.txt");
        let import = || prepare(Source::File(path.clone()), &[]);
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(import().err(), Some(ImportError::InvalidEncoding));
        std::fs::write(&path, URI).unwrap();
        assert_eq!(import().unwrap().nodes.len(), 1);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_SUBSCRIPTION_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(import().err(), Some(ImportError::TooLarge));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
