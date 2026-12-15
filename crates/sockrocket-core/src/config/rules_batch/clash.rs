//! Clash rule providers and the rules section of a full profile.
//! Deserialize only the selected sequence. Do not surface profile data in errors.
use serde::{
    Deserialize, Deserializer,
    de::{Error, SeqAccess, Visitor},
};

use super::BatchLineError;
use crate::config::rule_list::{MAX_RULE_LIST_BYTES, MAX_RULE_LIST_RULES};

#[derive(Deserialize)]
struct Profile {
    #[serde(alias = "rules")]
    payload: Entries,
}

struct Entries(Vec<String>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Entries;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a list of Clash rules")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Entries, A::Error> {
                let mut entries = Vec::new();
                // YAML aliases can expand far beyond the size of the input.
                let mut remaining = MAX_RULE_LIST_BYTES;
                while let Some(line) = seq.next_element::<String>()? {
                    if entries.len() >= MAX_RULE_LIST_RULES
                        || line.len() > remaining
                        || line.contains(['\n', '\r', '\0'])
                    {
                        return Err(A::Error::custom("invalid or oversized rule list"));
                    }
                    remaining -= line.len();
                    entries.push(line);
                }
                Ok(Entries(entries))
            }
        }
        deserializer.deserialize_seq(List)
    }
}

fn key(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    let name = name.trim().trim_matches(['\'', '"']);
    matches!(name, "rules" | "payload").then_some(name)
}

pub(super) fn is_yaml(text: &str) -> bool {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'));
    let Some(first) = lines.next() else {
        return false;
    };
    first.starts_with(['[', '{'])
        || first.starts_with("- ")
        || first == "---"
        || first.split_once(':').is_some_and(|(name, _)| {
            matches!(
                name.trim(),
                "proxies"
                    | "proxy-groups"
                    | "proxy-providers"
                    | "rule-providers"
                    | "mixed-port"
                    | "secret"
            )
        })
        || key(first).is_some()
        || lines.any(|s| key(s).is_some())
}

// Some domain providers omit the quotes around a leading "*.". YAML
// reads that as an alias. Only repair single wildcard hosts in block rows,
// without interpreting aliases or changing the number of lines.
fn quote_wildcards(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("- *.") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.trim_start().strip_prefix("- ")
            && rest.starts_with("*.")
        {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (host, tail) = rest.split_at(end);
            if (tail.trim().is_empty() || tail.trim_start().starts_with('#'))
                && host
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '*'))
            {
                out.push_str(&line[..line.len() - rest.len()]);
                out.push('\'');
                out.push_str(host);
                out.push('\'');
                out.push_str(tail);
                continue;
            }
        }
        out.push_str(line);
    }
    out.into()
}

// Return original 1-based line numbers for block sequences. For an inline
// flow sequence, use the location of the containing key.
pub(super) fn entries(text: &str) -> Result<Vec<(usize, String)>, BatchLineError> {
    let (start, first) = text
        .lines()
        .enumerate()
        .find(|(_, s)| {
            let s = s.trim();
            !s.is_empty() && !s.starts_with('#') && s != "---"
        })
        .unwrap_or_default();
    let bare = first.trim_start().starts_with("- ") || first.trim_start().starts_with('[');
    let (header, classical) = if bare {
        (start, false)
    } else {
        let indent = first.len() - first.trim_start().len();
        text.lines()
            .enumerate()
            .filter(|(_, line)| line.len() - line.trim_start().len() == indent)
            .find_map(|(i, line)| key(line).map(|k| (i, k == "rules")))
            .unwrap_or((start, false))
    };
    let invalid = |line| BatchLineError {
        line,
        message: "请检查 Clash YAML 的 rules 或 payload 列表，单条规则需为一行文本，最多 32768 条"
            .into(),
    };
    if text.len() > MAX_RULE_LIST_BYTES {
        return Err(invalid(header + 1));
    }
    let document = quote_wildcards(text);
    let parsed = if bare {
        serde_yaml::from_str::<Entries>(&document)
    } else {
        serde_yaml::from_str::<Profile>(&document).map(|p| p.payload)
    }
    .map_err(|e| invalid(e.location().map_or(header + 1, |loc| loc.line())))?;
    let mut locations = text
        .lines()
        .enumerate()
        .skip(header)
        .filter_map(|(i, line)| line.trim_start().starts_with("- ").then_some(i + 1));
    let mut result = Vec::with_capacity(parsed.0.len());
    for value in parsed.0 {
        let line = locations.next().unwrap_or(header + 1);
        let trimmed = value.trim();
        // A YAML flow sequence with unquoted CSV is several scalars. Never
        // accidentally turn DOMAIN,example.org,DIRECT into three host rules.
        if trimmed.is_empty()
            || (!trimmed.contains(',')
                && (classical
                    || super::known_rule_type(trimmed).is_some()
                    || unsupported(trimmed).is_some()))
        {
            return Err(invalid(line));
        }
        result.push((line, value));
    }
    Ok(result)
}

// Known selectors without a corresponding destination matcher. The read-only
// preview counts these; strict paste/replacement must reject them.
pub(super) fn unsupported(kind: &str) -> Option<&'static str> {
    const KINDS: &[&str] = &[
        "DOMAIN-REGEX",
        "GEOSITE",
        "IP-ASN",
        "IP-SUFFIX",
        "SRC-GEOIP",
        "SRC-IP-ASN",
        "SRC-IP-CIDR",
        "SRC-IP-CIDR6",
        "SRC-IP-SUFFIX",
        "SRC-PORT",
        "IN-PORT",
        "IN-TYPE",
        "IN-USER",
        "IN-NAME",
        "REMATCH-NAME",
        "PROCESS-NAME",
        "PROCESS-NAME-WILDCARD",
        "PROCESS-NAME-REGEX",
        "PROCESS-PATH",
        "PROCESS-PATH-WILDCARD",
        "PROCESS-PATH-REGEX",
        "UID",
        "NETWORK",
        "DSCP",
        "RULE-SET",
        "SUB-RULE",
        "AND",
        "OR",
        "NOT",
    ];
    KINDS.iter().copied().find(|k| kind.eq_ignore_ascii_case(k))
}

pub(super) fn omission(line: &str) -> Option<&'static str> {
    let (kind, rest) = line.split_once(',')?;
    let kind = kind.trim();
    if rest.trim().is_empty() {
        return None;
    }
    if let Some(name) = unsupported(kind) {
        return Some(name);
    }
    if kind.eq_ignore_ascii_case("MATCH") || kind.eq_ignore_ascii_case("FINAL") {
        return Some("MATCH");
    }
    super::known_rule_type(kind)?;
    for field in rest.split(',').skip(1).map(str::trim) {
        if field.eq_ignore_ascii_case("src") {
            return Some("src");
        }
        if field.eq_ignore_ascii_case("pass") {
            return Some("PASS");
        }
    }
    None
}
