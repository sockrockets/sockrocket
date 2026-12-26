//! Read-only downloads for importing a public rule list into one selected group.
mod mrs;

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, ensure};

#[cfg(test)]
use super::rules_batch::parse_batch_rules_in_group;
use super::rules_batch::{format_rule_clash_line, parse_document};
use super::subscription::{BodyError, check_download_response, subscription_client};

// Keep downloaded and normalized text bounded on Merlin; the editable RPC envelope has a separate budget.
pub const MAX_RULE_LIST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_RULE_LIST_RULES: usize = 32_768;
pub const RULE_LIST_TIMEOUT_SECS: u64 = 30;

#[derive(Debug)]
pub struct RuleListPreview {
    pub text: String,
    pub count: usize,
    pub packed_domains: usize,
    pub skipped: std::collections::BTreeMap<&'static str, usize>,
}

pub fn validate_rule_list_url(input: &str) -> Result<()> {
    ensure!(input.len() <= 4096, "规则链接过长");
    super::subscription::validate_subscription_url(input)
        .map_err(|_| anyhow::anyhow!("请填写有效的 HTTP 或 HTTPS 规则链接"))?;
    let url = url::Url::parse(input)?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "规则链接不能包含用户名或密码"
    );
    Ok(())
}

/// Produce explicit actions and remove group directives. Remote text must not
/// redirect an import to another group. Nothing is persisted here.
pub fn preview_rule_list(text: &str, target: &str, group: &str) -> Result<RuleListPreview> {
    ensure!(text.len() <= MAX_RULE_LIST_BYTES, "规则列表超过 2 MiB 限制");
    let mut skipped = std::collections::BTreeMap::new();
    let parsed = parse_document(text, target, group, Some(&mut skipped));
    if let Some(error) = parsed.errors.first() {
        anyhow::bail!(
            "第 {} 行无法解析：{}；未导入任何规则",
            error.line,
            error.message
        );
    }
    let omissions = skipped
        .iter()
        .map(|(kind, count)| format!("{kind} × {count}"))
        .collect::<Vec<_>>()
        .join("、");
    if parsed.rules.is_empty() && !skipped.is_empty() {
        anyhow::bail!("没有可导入的规则；当前不支持 {omissions}");
    }
    ensure!(!parsed.rules.is_empty(), "没有可导入的规则");
    ensure!(
        parsed.rules.len() <= MAX_RULE_LIST_RULES,
        "一次最多导入 32768 条规则"
    );
    ensure!(
        parsed.rules.iter().all(|r| r.is_global_destination()),
        "规则组导入只支持目的规则；设备来源和默认出口请在绑定处配置"
    );
    let text = parsed
        .rules
        .iter()
        .map(format_rule_clash_line)
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        text.len() <= MAX_RULE_LIST_BYTES,
        "展开后的规则列表超过 2 MiB 限制"
    );
    Ok(RuleListPreview {
        text,
        count: parsed.rules.len(),
        packed_domains: 0,
        skipped,
    })
}

pub async fn fetch_rule_list(
    url: &str,
    target: &str,
    group: &str,
    socks: Option<SocketAddr>,
) -> Result<RuleListPreview> {
    validate_rule_list_url(url)?;
    let bytes = tokio::time::timeout(Duration::from_secs(RULE_LIST_TIMEOUT_SECS), async {
        match download(url, None).await {
            Ok(bytes) => Ok(bytes),
            Err(direct) => match socks {
                Some(address) if direct.allows_fallback() => {
                    download(url, Some(address)).await.map_err(|err| err.error)
                }
                _ => Err(direct.error),
            },
        }
    })
    .await
    .context("读取规则超时，请稍后重试")??;
    preview_rule_list_bytes(&bytes, target, group)
}

/// Preview an already downloaded MRS or text list using the same limits as URL imports.
pub fn preview_rule_list_bytes(bytes: &[u8], target: &str, group: &str) -> Result<RuleListPreview> {
    ensure!(
        bytes.len() <= MAX_RULE_LIST_BYTES,
        "规则列表超过 2 MiB 限制"
    );
    if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return mrs::preview(bytes, target, group).context("无法读取 MRS 规则集");
    }
    let text = std::str::from_utf8(bytes).context("规则列表须为 UTF-8 文本或 Mihomo MRS 规则集")?;
    preview_rule_list(text, target, group)
}

async fn download(url: &str, socks: Option<SocketAddr>) -> Result<Vec<u8>, BodyError> {
    // Reuse router DNS handling, verified TLS, bounded redirects and SOCKS support.
    let client = subscription_client(socks, true)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.without_url())
        .context("读取规则链接失败")?;
    check_download_response(&response, "规则链接返回")?;
    Ok(read_body(response).await?)
}

async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let html = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| s.to_ascii_lowercase().contains("text/html"));
    ensure!(!html, "链接返回的是网页，请使用规则文件直链");
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= MAX_RULE_LIST_BYTES as u64),
        "规则列表超过 2 MiB 限制"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.without_url())
        .context("读取规则内容失败")?
    {
        ensure!(
            chunk.len() <= MAX_RULE_LIST_BYTES.saturating_sub(bytes.len()),
            "规则列表超过 2 MiB 限制"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_preview_keeps_actions_but_cannot_switch_groups() {
        let result = preview_rule_list("\u{feff}# > service\nDOMAIN,example.invalid\n#DOMAIN,disabled.invalid\n# @group Other\nGEOIP,CN,DIRECT\nDOMAIN,example.invalid", "group:Japan", "Emby").unwrap();
        assert_eq!(result.count, 3);
        assert_eq!(
            result.text,
            "DOMAIN,example.invalid,group:Japan\nGEOIP,CN,DIRECT\nDOMAIN,example.invalid,group:Japan"
        );
        let reparsed = parse_batch_rules_in_group(&result.text, "proxy", "Emby");
        assert!(reparsed.rules.iter().all(|r| r.group == "Emby"));
    }

    #[test]
    fn clash_ipv6_lists_preview_supported_rules_and_report_omissions() {
        let preview = preview_rule_list("DOMAIN,example.test\nIP-CIDR6,2001:db8::/32,no-resolve\nIP-ASN,64496\nPROCESS-NAME,example", "proxy", "Messaging").unwrap();
        assert_eq!(preview.count, 2);
        assert_eq!(preview.text.lines().count(), preview.count);
        assert_eq!(preview.skipped["IP-ASN"], 1);
        assert_eq!(preview.skipped["PROCESS-NAME"], 1);
        let round_trip = parse_batch_rules_in_group(&preview.text, "proxy", "Messaging");
        assert!(round_trip.errors.is_empty());
        assert_eq!(round_trip.rules[1].rule_type, "ip-cidr");
        assert_eq!(round_trip.rules[1].pattern, "2001:db8::/32");
        assert!(
            preview_rule_list("IP-ASN,64496\nIP-CIDR6,192.0.2.0/24", "proxy", "Messaging")
                .unwrap_err()
                .to_string()
                .contains("第 2 行")
        );
        assert!(preview_rule_list("PROCESS-NAME,example", "proxy", "Messaging").is_err());
    }

    #[test]
    fn provider_patterns_keep_their_scope_through_preview_and_routing() {
        use crate::router::{RouteAction, Router, RuleSet};
        let yaml = "\u{feff}# list\r\npayload:\r\n  - 'Api.Example.org'  # exact\r\n  - '+.example.net'\n  - '*.one.test'\n  - '.sub.test'\n  - '*.*.two.test'\n  - '+.例子.测试'\n  - 2001:db8::5\n  - '192.0.2.0/24'\n";
        let preview = preview_rule_list(yaml, "direct", "MyList").unwrap();
        assert_eq!(preview.count, 8);
        assert_eq!(
            preview.text.lines().next().unwrap(),
            "DOMAIN,api.example.org,DIRECT"
        );
        assert!(
            preview
                .text
                .contains("DOMAIN-SUFFIX,xn--fsqu00a.xn--0zwm56d,DIRECT")
        );
        assert!(preview.text.contains("IP-CIDR,2001:db8::5/128,DIRECT"));
        let parsed = parse_batch_rules_in_group(&preview.text, "proxy", "MyList");
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.rules.len(), preview.count);
        let router = Router::new(RuleSet::from_config(&parsed.rules));
        for host in [
            "api.example.org",
            "example.net",
            "deep.a.example.net",
            "a.one.test",
            "a.sub.test",
            "a.b.sub.test",
            "x.y.two.test",
            "192.0.2.255",
            "2001:db8::5",
        ] {
            assert_eq!(router.route(host, 443), RouteAction::Direct, "{host}");
        }
        for host in [
            "inner.api.example.org",
            "notexample.net",
            "one.test",
            "a.b.one.test",
            "sub.test",
            "a.two.test",
            "x.y.z.two.test",
            "192.0.3.0",
            "2001:db8::6",
        ] {
            assert_eq!(router.route(host, 443), RouteAction::Proxy, "{host}");
        }
        let unquoted = preview_rule_list(
            "payload:\n  - *.one.test  # host\n  - 'DOMAIN,other.test,HK#1'",
            "direct",
            "List",
        )
        .unwrap();
        assert_eq!(
            unquoted.text,
            "DOMAIN-PATTERN,*.one.test,DIRECT\nDOMAIN,other.test,DIRECT"
        );
        let plain = preview_rule_list("a.test\n+.b.test\n*.one.test", "direct", "List").unwrap();
        assert!(
            plain
                .text
                .starts_with("DOMAIN,a.test,DIRECT\nDOMAIN-SUFFIX,b.test,DIRECT")
        );
        assert_eq!(
            preview_rule_list("a.test", "direct", "List").unwrap().text,
            "DOMAIN-SUFFIX,a.test,DIRECT"
        );
    }

    #[test]
    fn full_clash_profile_extracts_only_destinations_and_reports_omissions() {
        let text = r#"mixed-port: 7890
proxies:
  - { name: local, password: private-value, type: ss }
rules:
  - DOMAIN-WILDCARD,api-?.*.Example.org,节点选择
  - "DOMAIN,deny.example,REJECT-DROP"
  - IP-CIDR6,2001:db8::/32,DIRECT,no-resolve
  - GEOIP,private,no-resolve
  - DST-PORT,80/443/8000-8010,REJECT
  - PROCESS-NAME,app,DIRECT
  - GEOSITE,cn,DIRECT
  - IP-CIDR,10.0.0.0/8,PROXY,src
  - RULE-SET,foreign,PROXY
  - AND,((NETWORK,UDP),(DST-PORT,443)),DIRECT
  - MATCH,节点选择
proxy-groups:
  - {name: group, type: select, proxies: [local]}
"#;
        let p = preview_rule_list(text, "group:Video", "Test").unwrap();
        assert_eq!(
            p.text,
            "DOMAIN-WILDCARD,api-?.*.example.org,group:Video\nDOMAIN,deny.example,REJECT\nIP-CIDR,2001:db8::/32,DIRECT\nGEOIP,PRIVATE,group:Video\nDST-PORT,80,REJECT\nDST-PORT,443,REJECT\nDST-PORT,8000-8010,REJECT"
        );
        assert_eq!(p.count, 7);
        for key in ["PROCESS-NAME", "GEOSITE", "src", "RULE-SET", "AND", "MATCH"] {
            assert_eq!(p.skipped[key], 1, "{key}");
        }
        let batch = parse_batch_rules_in_group(&p.text, "proxy", "Test");
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        assert!(
            batch
                .rules
                .iter()
                .all(|r| r.group == "Test" && crate::router::validate_rule(r).is_ok())
        );
        assert!(
            preview_rule_list("rules: ['GEOSITE,cn', 'MATCH,DIRECT']", "proxy", "Test")
                .unwrap_err()
                .to_string()
                .contains("GEOSITE")
        );
    }

    #[test]
    fn clash_lists_report_bad_rows_and_reject_ambiguous_or_truncated_data() {
        let bad = "proxies: [{password: secret-value}]\nrules:\n  - GEOSITE,cn\n  # comment\n  - DOMAIN,,DIRECT";
        let error = preview_rule_list(bad, "direct", "Test")
            .unwrap_err()
            .to_string();
        assert!(error.contains("第 5 行"), "{error}");
        let nested = "rule-providers:\n  list:\n    payload:\n      - ignored.test\nrules:\n  - DOMAIN,,PROXY";
        assert!(
            preview_rule_list(nested, "proxy", "G")
                .unwrap_err()
                .to_string()
                .contains("第 6 行")
        );
        for text in [
            "payload: [DOMAIN,example.org,DIRECT]",
            "payload: ['DOMAIN-KEYWORD,word#suffix,PROXY']",
            "rules: ['DOMAIN,ok.test', 'TYPO,secret-value,DIRECT']",
            "payload: [\"DOMAIN,ok.test\\nMATCH,DIRECT\"]",
            "payload: [ {password: secret-value} ]",
            "proxies: [{password: secret-value}]",
            "payload:\n  - DOMAIN,ok.test\n  - 'unclosed",
            "payload: ['DOMAIN,ok.test']\nrules: ['DOMAIN,other.test']",
            "DOMAIN,ok.test\nDOMAIN,,DIRECT",
            "DOMAIN,ok.test\nIP-CIDR,192.0.2.0/24,DIRECT,typo",
            "DOMAIN,ok.test\nDST-PORT,443/0,PROXY",
        ] {
            let error = preview_rule_list(text, "direct", "Test")
                .unwrap_err()
                .to_string();
            assert!(!error.contains("secret-value"));
        }
        let oversized = format!("DST-PORT,{}443,DIRECT", "80/".repeat(MAX_RULE_LIST_RULES));
        assert!(preview_rule_list(&oversized, "proxy", "Test").is_err());
    }

    #[test]
    fn yaml_flow_lists_and_bare_sequences_support_quoted_rules() {
        for input in [
            "payload: ['DOMAIN,a.test', 'IP-CIDR,192.0.2.0/24,no-resolve']",
            "rules: [\"DOMAIN,a.test\", 'IP-CIDR,192.0.2.0/24,no-resolve']",
            "---\n- 'DOMAIN,a.test'\n- IP-CIDR,192.0.2.0/24,no-resolve\n...",
            " # header\n'DOMAIN,a.test'\n\"IP-CIDR,192.0.2.0/24,no-resolve\"",
        ] {
            let preview = preview_rule_list(input, "group:Local", "Test").unwrap();
            assert_eq!(
                preview.text,
                "DOMAIN,a.test,group:Local\nIP-CIDR,192.0.2.0/24,group:Local"
            );
        }
    }

    #[test]
    fn large_cidr_list_keeps_ipv4_and_ipv6_and_counts_skipped_asns() {
        use std::fmt::Write;
        let mut raw = String::new();
        for n in 0..12_500 {
            writeln!(raw, "IP-CIDR,10.{}.{}.0/24,no-resolve", n / 256, n % 256).unwrap();
        }
        for n in 0..5_428 {
            writeln!(raw, "IP-CIDR6,2001:db8:{n:x}::/48,no-resolve").unwrap();
        }
        for n in 0..5_076 {
            writeln!(raw, "IP-ASN,{},no-resolve", n + 1).unwrap();
        }
        assert!(raw.len() > 256 * 1024);
        let result = preview_rule_list(&raw, "direct", "国内").unwrap();
        assert_eq!(result.count, 17_928);
        assert_eq!(result.skipped["IP-ASN"], 5_076);
        let parsed = parse_batch_rules_in_group(&result.text, "proxy", "国内");
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.rules.len(), result.count);
        assert!(
            parsed
                .rules
                .iter()
                .all(|r| r.target == "direct" && r.group == "国内")
        );
    }

    #[test]
    fn invalid_empty_and_oversized_lists_are_atomic() {
        for text in [
            "# comment\n",
            "DOMAIN,ok.invalid\nNOT-A-TYPE,bad",
            "<html>error</html>",
        ] {
            assert!(preview_rule_list(text, "proxy", "Emby").is_err());
        }
        assert!(preview_rule_list(&"#".repeat(MAX_RULE_LIST_BYTES + 1), "proxy", "Emby").is_err());
        assert!(
            preview_rule_list(
                &"DOMAIN,x.invalid\n".repeat(MAX_RULE_LIST_RULES + 1),
                "proxy",
                "Emby"
            )
            .is_err()
        );
        for url in [
            "file:///etc/passwd",
            "https://",
            "https://user:secret@example.invalid/list",
            "https://example.invalid/white space",
        ] {
            assert!(validate_rule_list_url(url).is_err());
        }
    }

    async fn response_server(response: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(&response).await;
        });
        format!("http://{address}/list")
    }

    #[tokio::test]
    async fn http_lists_and_failures_are_bounded() {
        let body = "# comment\nDOMAIN,example.invalid\nGEOIP,CN,DIRECT";
        let url = response_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        )
        .await;
        let preview = fetch_rule_list(&url, "group:Japan", "Emby", None)
            .await
            .unwrap();
        assert_eq!(preview.count, 2);
        assert_eq!(preview.text.lines().count(), preview.count);
        assert!(preview.text.contains("group:Japan"));
        // A complete first rule is valid text even when the server omitted the rest.
        for status in [
            "206 Partial Content",
            "200 OK\r\nContent-Range: bytes 0-3/100",
        ] {
            let url = response_server(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes(),
            )
            .await;
            let error = fetch_rule_list(&url, "proxy", "Emby", None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("partial content"));
        }
        for response in [
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 9999999\r\n\r\n".to_vec(),
            [
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".as_slice(),
                &vec![b'#'; MAX_RULE_LIST_BYTES + 1],
            ]
            .concat(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n\xff".to_vec(),
        ] {
            let url = response_server(response).await;
            assert!(fetch_rule_list(&url, "proxy", "Emby", None).await.is_err());
        }
    }
}
