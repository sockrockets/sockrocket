//! Batch import/export for routing rules.
//!
//! Accepted line formats (blank lines and `#` comments ignored):
//! - Plain domain → `domain-suffix` (e.g. `example.com`)
//! - Plain IP / CIDR (bare IPv4 becomes /32, IPv6 becomes /128)
//! - Clash providers and YAML rules lists, including label wildcards
//! - Clash-style: `DOMAIN-SUFFIX,example.com,PROXY`
//! - Explicit: `domain-suffix example.com proxy` or `domain-suffix:example.com->proxy`
//! - Port: `dst-port 443 proxy` / `PORT,443,DIRECT`
//! - Final: `MATCH,PROXY` / `final proxy`

mod clash;

use crate::config::{
    model::RoutingRule,
    rule_list::{MAX_RULE_LIST_BYTES, MAX_RULE_LIST_RULES},
};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

/// Conflicts are local to a rule group and client source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchConflict {
    /// Keep the existing rule; count as skipped.
    #[default]
    Skip,
    /// Overwrite target / enabled / priority on the existing entry.
    Replace,
    /// As above, but keep the matched rule's priority when none was supplied.
    ReplaceKeepPriority,
}

/// One failed line from a batch parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchLineError {
    /// 1-based source line number.
    pub line: usize,
    pub message: String,
}

/// Result of parsing a batch text block.
#[derive(Debug, Clone, Default)]
pub struct BatchParseResult {
    pub rules: Vec<RoutingRule>,
    pub errors: Vec<BatchLineError>,
}

/// Stats from merging parsed rules into an existing list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchMergeStats {
    pub added: usize,
    pub replaced: usize,
    pub skipped: usize,
}

/// Parse multi-line rule text into [`RoutingRule`]s.
///
/// `default_target` is used when a line does not specify an action.
/// `default_group` is assigned when a rule has no group yet; lines of the form
/// `# @group Name` switch the active group for following lines.
pub fn parse_batch_rules(text: &str, default_target: &str) -> BatchParseResult {
    parse_batch_rules_in_group(text, default_target, "")
}

/// Like [`parse_batch_rules`] with an initial group for lines before any
/// `# @group` directive.
pub fn parse_batch_rules_in_group(
    text: &str,
    default_target: &str,
    default_group: &str,
) -> BatchParseResult {
    parse_document(text, default_target, default_group, None)
}

/// The Merlin type selector is only a hint for lists of untyped patterns.
/// Never split Clash selector names and actions into individual domains.
pub fn parse_rule_input(
    text: &str,
    rule_type: &str,
    default_target: &str,
    group: &str,
) -> BatchParseResult {
    let text = text.trim_start_matches('\u{feff}');
    let mixed = !rule_type_supports_bulk(rule_type)
        || clash::is_yaml(text)
        || text.lines().any(|raw| {
            let line = raw.trim();
            if is_comment(line) {
                return false;
            }
            let head = line.split([',', ' ', ':', '\t']).next().unwrap_or("");
            // An unknown selector with a policy is still a rule, not a
            // comma-separated list of hostnames or GeoIP country codes.
            let selector = !head.contains('.')
                && line.split_once(',').is_some_and(|(_, rest)| {
                    head.contains('-')
                        || rest.rsplit_once(',').is_some_and(|(_, action)| {
                            normalize_target(action.trim()).is_some()
                                || (head.len() > 2 && head.bytes().all(|c| c.is_ascii_uppercase()))
                        })
                });
            known_rule_type(head).is_some()
                || head.eq_ignore_ascii_case("source")
                || clash::unsupported(head).is_some()
                || selector
                || line.starts_with(['\'', '"'])
                || (!matches!(rule_type, "domain-wildcard" | "domain-pattern")
                    && (line.starts_with(['+', '.']) || line.contains('*')))
                || (rule_type != "ip-cidr" && looks_like_cidr(line))
                || line.parse::<std::net::IpAddr>().is_ok()
        });
    if mixed {
        parse_batch_rules_in_group(text, default_target, group)
    } else {
        parse_typed_patterns(text, rule_type, default_target, group)
    }
}

fn is_comment(line: &str) -> bool {
    line.is_empty() || line.starts_with(['#', ';']) || line.starts_with("//")
}

pub(super) fn parse_document(
    text: &str,
    default_target: &str,
    default_group: &str,
    mut skipped: Option<&mut BTreeMap<&'static str, usize>>,
) -> BatchParseResult {
    let text = text.trim_start_matches('\u{feff}');
    let default_target = normalize_target(default_target).unwrap_or("proxy");
    let mut out = BatchParseResult::default();
    let mut active_group = default_group.trim().to_string();
    let yaml = clash::is_yaml(text);
    let entries;
    let lines: Box<dyn Iterator<Item = (usize, &str)> + '_> = if yaml {
        entries = match clash::entries(text) {
            Ok(rows) => rows,
            Err(e) => {
                out.errors.push(e);
                return out;
            }
        };
        Box::new(entries.iter().map(|(n, row)| (*n, row.as_str())))
    } else {
        Box::new(text.lines().enumerate().map(|(i, line)| (i + 1, line)))
    };
    let mut count = 0;
    // Expanding a port list duplicates the optional comment and group on
    // every rule. Bound that work independently of the input length.
    let mut metadata_budget = 4 * MAX_RULE_LIST_BYTES;
    // Text-only domain providers have no YAML header. Explicit provider
    // markers distinguish their exact bare hosts from legacy suffix lists.
    let provider = yaml
        || text.lines().any(|raw| {
            let line = raw.trim().trim_matches(['\'', '"']);
            !is_comment(line)
                && !line.contains(',')
                && (line.starts_with(['+', '.']) || line.contains('*'))
        });
    for (line_no, raw) in lines {
        let trimmed = raw.trim();
        if !yaml
            && skipped.is_none()
            && let Some(g) = parse_group_directive(trimmed)
        {
            active_group = g;
            continue;
        }
        if is_comment(trimmed) {
            continue;
        }
        count += 1;
        if count > MAX_RULE_LIST_RULES || out.rules.len() >= MAX_RULE_LIST_RULES {
            out.errors.push(BatchLineError {
                line: line_no,
                message: "一次最多导入 32768 条规则".into(),
            });
            break;
        }
        // YAML has already removed comments. A hash inside a quoted
        // policy name is data and must not truncate the selector.
        let (line, name) = if yaml {
            (trimmed, "")
        } else {
            split_line_and_name(trimmed)
        };
        let line = if !yaml
            && line.len() >= 2
            && line.starts_with(['\'', '"'])
            && line.as_bytes().first() == line.as_bytes().last()
        {
            line[1..line.len() - 1].trim()
        } else {
            line
        };
        if let Some(omitted) = skipped.as_deref_mut()
            && let Some(kind) = clash::omission(line)
        {
            *omitted.entry(kind).or_default() += 1;
            continue;
        }
        let remaining = MAX_RULE_LIST_RULES - out.rules.len();
        let parsed = if line.contains(',') {
            parse_clash_line(line, default_target, remaining)
        } else {
            parse_one_line(line, default_target, provider).map(|r| vec![r])
        };
        match parsed {
            Ok(rules) => {
                let name = if skipped.is_some() { "" } else { name };
                let cost = rules.len().saturating_mul(name.len() + active_group.len());
                if cost > metadata_budget {
                    out.errors.push(BatchLineError {
                        line: line_no,
                        message: "展开后的分组或备注过长".into(),
                    });
                    break;
                }
                metadata_budget -= cost;
                for mut rule in rules {
                    rule.name = name.to_owned();
                    rule.group.clone_from(&active_group);
                    out.rules.push(rule);
                }
            }
            Err(message) => {
                out.errors.push(BatchLineError {
                    line: line_no,
                    message: if yaml {
                        "Clash 规则类型、匹配内容或附加参数无效".into()
                    } else {
                        message
                    },
                });
                if skipped.is_some() {
                    break;
                }
            }
        }
    }
    out
}

/// Build one rule of a fixed type (used by single-add UI).
pub fn make_typed_rule(
    rule_type: &str,
    pattern: &str,
    target: &str,
    group: &str,
) -> Result<RoutingRule, String> {
    let target = normalize_target(target).unwrap_or("proxy");
    let typ = known_rule_type(rule_type).unwrap_or("domain-suffix");
    let mut rule = build_rule(typ, pattern.trim(), target)?;
    rule.group = group.trim().to_string();
    if typ == "domain-set" {
        let (_, keep) = index_batch(std::slice::from_ref(&rule), DuplicateOrder::First);
        retain_members(&mut rule, &mut keep.into_iter());
    }
    Ok(rule)
}

/// Whether this rule type accepts many patterns pasted at once (one per line).
pub fn rule_type_supports_bulk(rule_type: &str) -> bool {
    matches!(
        rule_type,
        "domain"
            | "domain-suffix"
            | "domain-keyword"
            | "domain-wildcard"
            | "domain-pattern"
            | "ip-cidr"
            | "geoip"
    )
}

/// Parse a paste block as many patterns of a **fixed** `rule_type`.
///
/// Each non-empty, non-comment line becomes one rule. Comma-separated tokens
/// on the same line are also expanded (handy for domain lists).
pub fn parse_typed_patterns(
    text: &str,
    rule_type: &str,
    target: &str,
    group: &str,
) -> BatchParseResult {
    let target = normalize_target(target).unwrap_or("proxy");
    let mut out = BatchParseResult::default();
    let Some(typ) = known_rule_type(rule_type) else {
        out.errors.push(BatchLineError {
            line: 1,
            message: "Unknown rule type".into(),
        });
        return out;
    };
    let group = group.trim();
    let split_words = matches!(typ, "domain" | "domain-suffix" | "domain-keyword" | "geoip");
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if is_comment(trimmed) {
            continue;
        }
        // Strip trailing "# comment" that is not part of the pattern.
        let (line, _) = split_line_and_name(raw);
        if line.is_empty() {
            continue;
        }
        let tokens = line
            .split(|c: char| c == ',' || (split_words && (c == ';' || c.is_whitespace())))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        for token in tokens {
            if out.rules.len() + out.errors.len() >= MAX_RULE_LIST_RULES
                || (out.rules.len() + 1).saturating_mul(group.len()) > 4 * MAX_RULE_LIST_BYTES
            {
                out.errors.push(BatchLineError {
                    line: line_no,
                    message: "规则数量或分组名称长度超出限制".into(),
                });
                return out;
            }
            match build_rule(typ, token, target) {
                Ok(mut rule) => {
                    rule.group = group.to_owned();
                    out.rules.push(rule);
                }
                Err(message) => out.errors.push(BatchLineError {
                    line: line_no,
                    message,
                }),
            }
        }
    }
    out
}

fn parse_group_directive(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix('#')?.trim_start_matches('#').trim();
    let (prefix, name) = rest.split_at_checked("@group".len())?;
    prefix
        .eq_ignore_ascii_case("@group")
        .then(|| name.trim().to_owned())
}

/// Split `body  # optional name` — full-line comments become empty body.
fn split_line_and_name(raw: &str) -> (&str, &str) {
    let (body, name) = raw.split_once('#').unwrap_or((raw, ""));
    (body.trim(), name.trim())
}

/// One Clash-style line: `TYPE,pattern,TARGET` or `MATCH,TARGET`.
/// Destination CSV with a native SOURCE prefix when the rule is device-scoped.
pub fn format_rule_clash_line(rule: &RoutingRule) -> String {
    let line = format_rule_destination_line(rule);
    if rule.source.is_empty() {
        line
    } else {
        format!("SOURCE,{},{}", rule.source, line)
    }
}
fn format_rule_destination_line(rule: &RoutingRule) -> String {
    let typ = export_type(&rule.rule_type);
    if matches!(rule.rule_type.as_str(), "match" | "final") {
        format!("{},{}", typ, export_target(&rule.target))
    } else {
        format!("{},{},{}", typ, rule.pattern, export_target(&rule.target))
    }
}

/// Export destination rules as Clash lines; device scopes use the native SOURCE prefix.
pub fn format_rules_export(rules: &[RoutingRule]) -> String {
    use crate::config::rule_groups::group_rules_for_display;
    let mut lines = Vec::with_capacity(rules.len() + 4);
    lines.push("# Sockrocket rules export — one rule per line".to_string());
    lines.push("# @group Name switches group; trailing # is rule name".to_string());
    for bucket in group_rules_for_display(rules) {
        lines.push(format!("# @group {}", bucket.name));
        for &i in &bucket.indices {
            let r = &rules[i];
            let name_suffix = if r.name.is_empty() {
                String::new()
            } else {
                format!("  # {}", r.name.replace('\n', " "))
            };
            if !r.enabled {
                lines.push(format!(
                    "# disabled: {}{}",
                    format_rule_clash_line(r),
                    name_suffix
                ));
                continue;
            }
            lines.push(format!("{}{}", format_rule_clash_line(r), name_suffix));
        }
    }
    lines.join("\n")
}

// Index only the incoming scopes. Importing one line must not expand an
// unrelated group's MRS sets or build a second index over the whole config.
type Scope<'a> = (&'a str, Cow<'a, str>);
type RuleMatch<'a> = (&'a str, Cow<'a, str>);
type Pending<'a> = HashMap<Scope<'a>, HashMap<RuleMatch<'a>, Member>>;

#[derive(Clone, Copy)]
struct Member {
    line: usize,
    offset: usize,
}

fn same_scope(a: &RoutingRule, b: &RoutingRule) -> bool {
    a.group == b.group && a.source == b.source
}

fn scope<'a>(group: &'a str, source: &'a str) -> Scope<'a> {
    let source = source.trim();
    let source = if source.is_empty() {
        Cow::Borrowed("")
    } else {
        crate::router::normalize_rule_source(source)
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(source))
    };
    (group.trim(), source)
}

// DOMAIN-SET is a storage format. Its members have the same identity as
// standalone exact / suffix rules, even in a manually edited configuration.
fn match_key<'a>(kind: &'a str, value: &'a str) -> RuleMatch<'a> {
    let (kind, value) = match kind {
        "domain-set" => match value.strip_prefix("+.") {
            Some(suffix) => ("domain-suffix", suffix),
            None => ("domain", value),
        },
        "match" | "final" => return ("match", Cow::Borrowed("*")),
        "domain" | "domain-suffix" => (kind, value),
        _ => return (kind, Cow::Borrowed(value)),
    };
    let domain = value.trim().trim_matches('.');
    let name = if domain
        .bytes()
        .any(|c| c.is_ascii_uppercase() || !c.is_ascii())
    {
        normalize_domain(domain)
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(domain))
    } else {
        Cow::Borrowed(domain)
    };
    (kind, name)
}

// A set is a single editor line even though its members match independently.
// Normalize legacy host addresses and domain spellings just as imports do.
pub(super) fn editor_key(rule: &RoutingRule) -> (&str, Cow<'_, str>, Cow<'_, str>) {
    let kind = match rule.rule_type.as_str() {
        "port" => "dst-port",
        "ip-cidr6" => "ip-cidr",
        other => other,
    };
    let value = rule.pattern.as_str();
    let (kind, pattern) = match kind {
        "domain" | "domain-suffix" | "final" | "match" => match_key(kind, value),
        // Large imported sets are already canonical. Avoid allocating one
        // normalized string per member when only looking up the original row.
        "domain-set"
            if value.split('|').all(|s| {
                !s.ends_with('.')
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'+' | b'-')
                    })
            }) =>
        {
            (kind, Cow::Borrowed(value))
        }
        _ => (
            kind,
            normalize_rule_pattern(kind, value)
                .map(Cow::Owned)
                .unwrap_or(Cow::Borrowed(value)),
        ),
    };
    (kind, pattern, scope("", &rule.source).1)
}

fn members(rule: &RoutingRule) -> impl Iterator<Item = &str> {
    let limit = if rule.rule_type == "domain-set" {
        usize::MAX
    } else {
        1
    };
    rule.pattern.splitn(limit, '|')
}

/// Build once per single-row edit, including when the new rule is a large set.
/// Editors reject overlaps instead of silently removing part of the submission.
pub fn rule_conflict_checker(incoming: &RoutingRule) -> impl Fn(&RoutingRule) -> bool + '_ {
    let (index, _) = index_batch(std::slice::from_ref(incoming), DuplicateOrder::First);
    move |other| {
        index
            .get(&scope(&other.group, &other.source))
            .is_some_and(|matches| {
                members(other).any(|s| matches.contains_key(&match_key(&other.rule_type, s)))
            })
    }
}

enum DuplicateOrder {
    First,
    Last,
    // The group editor round-trips rows with their saved flags and priorities.
    // Preserve the rule the router would use, including its position on ties.
    Effective,
}

// One flag per logical match, in paste order. Existing matches clear flags
// directly, so even a partial MRS import never needs a second hash lookup.
fn index_batch(incoming: &[RoutingRule], order: DuplicateOrder) -> (Pending<'_>, Vec<bool>) {
    use std::collections::hash_map::Entry;
    let mut pending = Pending::new();
    let mut keep = Vec::with_capacity(incoming.len());
    let mut line = 0;
    for group in incoming.chunk_by(same_scope) {
        let matches = pending
            .entry(scope(&group[0].group, &group[0].source))
            .or_default();
        for rule in group {
            for member in members(rule) {
                let current = Member {
                    line,
                    offset: keep.len(),
                };
                let entry = matches.entry(match_key(&rule.rule_type, member));
                match entry {
                    Entry::Vacant(slot) => {
                        slot.insert(current);
                        keep.push(true);
                    }
                    Entry::Occupied(mut slot) => {
                        let replace = match order {
                            DuplicateOrder::First => false,
                            DuplicateOrder::Last => true,
                            DuplicateOrder::Effective => {
                                let old = &incoming[slot.get().line];
                                (rule.enabled, rule.priority) > (old.enabled, old.priority)
                            }
                        };
                        if replace {
                            keep[slot.insert(current).offset] = false;
                        }
                        keep.push(replace);
                    }
                }
            }
            line += 1;
        }
    }
    (pending, keep)
}

fn retain_members(rule: &mut RoutingRule, keep: &mut impl Iterator<Item = bool>) -> bool {
    if rule.rule_type != "domain-set" {
        return keep.next().unwrap();
    }
    let mut duplicate = false;
    let kept: Vec<_> = members(rule)
        .filter(|_| {
            let take = keep.next().unwrap();
            duplicate |= !take;
            take
        })
        .collect();
    if kept.is_empty() {
        return false;
    }
    if duplicate {
        rule.pattern = kept.join("|");
    }
    true
}

// Keep one flag per input line so removing a duplicate never transfers its
// position relative to another group to the next surviving line.
pub(super) fn deduplicate_group(incoming: &mut [RoutingRule]) -> Vec<bool> {
    let (_, keep) = index_batch(incoming, DuplicateOrder::Effective);
    let mut keep = keep.into_iter();
    incoming
        .iter_mut()
        .map(|rule| retain_members(rule, &mut keep))
        .collect()
}

fn needs_update(old: &RoutingRule, new: &RoutingRule, conflict: BatchConflict) -> bool {
    conflict != BatchConflict::Skip
        && (old.target != new.target
            || old.enabled != new.enabled
            || (conflict == BatchConflict::Replace && old.priority != new.priority)
            || (!new.name.is_empty() && new.name != old.name))
}

// Replacements take effect in reverse paste order. Remember a changed
// priority so a later pasted line sees the priority before this replacement.
struct PriorityChange {
    position: usize,
    line: usize,
    before: i32,
}

struct BatchUpdates {
    changed: Vec<bool>,
    priorities: Vec<PriorityChange>,
    split: Vec<(usize, RoutingRule)>,
}

// Consume only the first matching saved row. Unrelated groups and
// pre-existing duplicate rows are never rewritten as a side effect.
fn update_existing(
    existing: &mut [RoutingRule],
    incoming: &[RoutingRule],
    conflict: BatchConflict,
    pending: &Pending<'_>,
    keep: &mut [bool],
) -> BatchUpdates {
    let mut changed = vec![false; incoming.len()];
    let mut priorities = Vec::new();
    let mut split = Vec::new();
    for (pos, old) in existing.iter_mut().enumerate() {
        let Some(matches) = pending.get(&scope(&old.group, &old.source)) else {
            continue;
        };
        let mut replacement = |row: &RoutingRule, member: &str| {
            let &Member { line: i, offset } = matches.get(&match_key(&row.rule_type, member))?;
            if !std::mem::take(&mut keep[offset]) || !needs_update(row, &incoming[i], conflict) {
                return None;
            }
            changed[i] = true;
            Some(i)
        };
        let mut apply = |row: &mut RoutingRule, i: usize, position: usize| {
            let new = &incoming[i];
            if conflict == BatchConflict::Replace && row.priority != new.priority {
                priorities.push(PriorityChange {
                    position,
                    line: i,
                    before: row.priority,
                });
                row.priority = new.priority;
            }
            row.remote_id = new.remote_id;
            row.target.clone_from(&new.target);
            row.enabled = new.enabled;
            if !new.name.is_empty() {
                row.name.clone_from(&new.name);
            }
        };
        if old.rule_type != "domain-set" {
            if let Some(i) = replacement(old, &old.pattern) {
                apply(old, i, pos + split.len());
            }
            continue;
        }

        // Split only at changes of action, retaining the original metadata
        // and position of unaffected members. Don't clone the large pattern.
        let pattern = std::mem::take(&mut old.pattern);
        let mut start = 0;
        let mut offset = 0;
        let mut previous: Option<usize> = None;
        for member in pattern.split('|') {
            let patch = replacement(old, member);
            let same = match (previous, patch) {
                (Some(a), Some(b)) => {
                    a == b
                        || (incoming[a].name == incoming[b].name
                            && !needs_update(&incoming[a], &incoming[b], conflict))
                }
                _ => previous == patch,
            };
            if offset > 0 && !same {
                let mut part = RoutingRule {
                    pattern: pattern[start..offset - 1].to_owned(),
                    ..old.clone()
                };
                if let Some(i) = previous {
                    apply(&mut part, i, pos + split.len());
                }
                split.push((pos, part));
                start = offset;
            }
            previous = patch;
            offset += member.len() + 1;
        }
        old.pattern = pattern;
        if start != 0 {
            old.pattern.drain(..start);
        }
        if let Some(i) = previous {
            apply(old, i, pos + split.len());
        }
    }
    BatchUpdates {
        changed,
        priorities,
        split,
    }
}

/// Synchronize one list. Unchanged lists and manual rules win conflicts,
/// including individual members of a packed MRS row. Use the group editor's
/// slots so a refresh does not move a list ahead of interleaved rules.
pub fn refresh_remote_list(
    rules: &mut Vec<RoutingRule>,
    list: &super::model::RemoteRuleList,
    mut incoming: Vec<RoutingRule>,
    pending_replacements: &[u32],
) -> Result<(), String> {
    let owns = |r: &RoutingRule| {
        r.remote_id == Some(list.id) && r.group.trim() == list.group && r.is_global_destination()
    };
    if incoming.is_empty() || incoming.iter().any(|r| !r.is_global_destination()) {
        return Err("远程列表未包含有效目的规则".into());
    }
    let enabled = rules
        .iter()
        .any(|r| r.enabled && r.group.trim() == list.group && r.is_global_destination());
    for row in &mut incoming {
        row.remote_id = Some(list.id);
        row.group.clone_from(&list.group);
        row.priority = list.priority;
        row.enabled = enabled;
    }
    let (pending, mut keep) = index_batch(&incoming, DuplicateOrder::Last);
    for row in rules.iter().filter(|r| !owns(r)) {
        // An old match from another *successful* download cannot suppress
        // this one. Its provider may have removed it during the same update.
        if row
            .remote_id
            .is_some_and(|id| pending_replacements.contains(&id))
        {
            continue;
        }
        if let Some(matches) = pending.get(&scope(&row.group, &row.source)) {
            for value in members(row) {
                if let Some(found) = matches.get(&match_key(&row.rule_type, value)) {
                    keep[found.offset] = false;
                }
            }
        }
    }
    drop(pending);
    let mut keep = keep.into_iter();
    incoming.retain_mut(|r| retain_members(r, &mut keep));
    if incoming.is_empty() {
        rules.retain(|r| !owns(r));
    } else if !rules.iter().any(owns) {
        // A previously all-duplicate list has no slots to replace.
        let pos = rules
            .iter()
            .position(|r| r.priority <= list.priority)
            .unwrap_or(rules.len());
        rules.splice(pos..pos, incoming);
    } else {
        super::rule_groups::save_rule_group_edits(rules, &list.group, incoming, owns, None, None)?;
    }
    Ok(())
}

/// Compatibility entry point. All imports now respect group boundaries.
#[deprecated(note = "use merge_batch_rules; duplicate matching is always group-local")]
pub fn merge_rules(
    existing: &mut Vec<RoutingRule>,
    incoming: Vec<RoutingRule>,
    conflict: BatchConflict,
    _within_group: bool,
) -> BatchMergeStats {
    merge_batch_rules(existing, incoming, conflict)
}

/// Merge a batch within each group and source, keeping old rows in place.
/// A partially new set counts as one addition. A changed existing row
/// counts as a replacement only when the input row adds no new members.
pub fn merge_batch_rules(
    existing: &mut Vec<RoutingRule>,
    incoming: Vec<RoutingRule>,
    conflict: BatchConflict,
) -> BatchMergeStats {
    // A repeated list usually has the same order, possibly with other
    // groups interleaved. One forward scan avoids indexing large MRS sets.
    if conflict == BatchConflict::Skip && incoming.len() <= existing.len() {
        let mut saved = existing.iter();
        if incoming.iter().all(|rule| {
            saved.any(|old| {
                same_scope(old, rule)
                    && old.rule_type == rule.rule_type
                    && old.pattern == rule.pattern
            })
        }) {
            return BatchMergeStats {
                skipped: incoming.len(),
                ..Default::default()
            };
        }
    }
    // Ordinary imports retain their paste-order semantics.
    let order = if conflict == BatchConflict::Skip {
        DuplicateOrder::Last
    } else {
        DuplicateOrder::First
    };
    let (pending, mut keep) = index_batch(&incoming, order);
    let BatchUpdates {
        changed,
        priorities,
        split,
    } = update_existing(existing, &incoming, conflict, &pending, &mut keep);
    drop(pending);
    let mut keep = keep.into_iter();
    let mut stats = BatchMergeStats::default();
    let mut new = Vec::new();
    for (i, mut rule) in incoming.into_iter().enumerate() {
        if retain_members(&mut rule, &mut keep) {
            new.push((i, rule));
        } else if changed[i] {
            stats.replaced += 1;
        } else {
            stats.skipped += 1;
        }
    }
    stats.added = new.len();
    if new.is_empty() && split.is_empty() {
        return stats;
    }
    new.sort_by_key(|(_, rule)| std::cmp::Reverse(rule.priority));
    let mut new = new.into_iter().peekable();
    let mut split = split.into_iter().peekable();
    let mut priorities = priorities.into_iter().peekable();
    let mut result = Vec::with_capacity(existing.len() + stats.added + split.len());
    let mut position = 0;
    let mut append = |old: RoutingRule| {
        let change = priorities.next_if(|p| p.position == position);
        position += 1;
        while let Some((line, rule)) = new.peek() {
            let priority = change
                .as_ref()
                .filter(|p| *line > p.line)
                .map_or(old.priority, |p| p.before);
            if rule.priority < priority {
                break;
            }
            result.push(new.next().unwrap().1);
        }
        result.push(old);
    };
    for (pos, old) in existing.drain(..).enumerate() {
        while let Some((_, part)) = split.next_if(|(i, _)| *i == pos) {
            append(part);
        }
        append(old);
    }
    result.extend(new.map(|(_, rule)| rule));
    *existing = result;
    stats
}

fn parse_one_line(line: &str, default_target: &str, provider: bool) -> Result<RoutingRule, String> {
    // Explicit arrow: type:pattern->target  /  type pattern -> target
    if let Some((left, right)) = line.split_once("->") {
        let target = normalize_target(right.trim())
            .ok_or_else(|| format!("Unknown target '{}'", right.trim()))?;
        return parse_typed_left(left.trim(), target);
    }
    // Whitespace: type pattern [target]
    let mut words = line.split_whitespace();
    if let (Some(first), Some(pattern)) = (words.next(), words.next())
        && let Some(typ) = known_rule_type(first)
    {
        let target = if let Some(action) = words.next() {
            normalize_target(action).ok_or_else(|| format!("Unknown target '{action}'"))?
        } else {
            default_target
        };
        return build_rule(typ, pattern, target);
    }
    // Colon form without arrow: type:pattern
    if let Some((typ, pat)) = line.split_once(':')
        && let Some(typ) = known_rule_type(typ)
    {
        return build_rule(typ, pat.trim(), default_target);
    }
    // Auto-detect plain value
    auto_detect(line, default_target, provider)
}

fn parse_clash_line(
    line: &str,
    default_target: &str,
    remaining: usize,
) -> Result<Vec<RoutingRule>, String> {
    let mut fields = line.split(',').map(str::trim);
    let mut kind = fields.next().unwrap_or_default();
    let mut source = String::new();
    if kind.eq_ignore_ascii_case("source") {
        source = crate::router::normalize_rule_source(fields.next().unwrap_or_default())?;
        if source.is_empty() {
            return Err("SOURCE requires an IP address or network".into());
        }
        kind = fields.next().unwrap_or_default();
    }
    let typ = known_rule_type(kind).ok_or_else(|| format!("Unknown rule type '{kind}'"))?;
    // The native PORT alias historically accepts blank separators.
    // Keep Clash selectors strict so an empty pattern cannot shift fields.
    let legacy_port = kind.eq_ignore_ascii_case("port");
    let mut parts: Vec<_> = fields
        .filter(|field| !legacy_port || !field.is_empty())
        .take(remaining + 3)
        .collect();
    if parts.len() > remaining + 2 {
        return Err("Too many rule fields".into());
    }
    if parts.is_empty() || parts.contains(&"") {
        return Err(format!("{typ} requires non-empty fields"));
    }
    if typ == "match" {
        let target = normalize_target(parts[0])
            .filter(|_| parts.len() == 1)
            .ok_or("MATCH/FINAL requires a target")?;
        let mut rule = build_rule(typ, "*", target)?;
        rule.source = source;
        return Ok(vec![rule]);
    }
    // Never turn a source condition into a destination rule, or silently
    // discard an additional condition we don't know how to match.
    if parts
        .last()
        .is_some_and(|s| s.eq_ignore_ascii_case("no-resolve"))
    {
        if !matches!(typ, "ip-cidr" | "ip-cidr6" | "geoip") || parts.len() < 2 {
            return Err("no-resolve requires an IP rule".into());
        }
        parts.pop();
    }
    let target = if parts.len() == 1
        || (typ == "dst-port" && parts.last().is_some_and(|s| is_port_list(s)))
    {
        default_target
    } else {
        let action = parts.pop().unwrap();
        if (action.starts_with("group:") || action.starts_with("node:"))
            && normalize_target(action).is_none()
        {
            return Err("Invalid group or node target".into());
        }
        if matches!(
            action.to_ascii_lowercase().as_str(),
            "src" | "no-resolve" | "pass"
        ) {
            return Err("Unsupported Clash rule modifier or action".into());
        }
        // Third-party policy names have no local identity. Use the selected
        // exit, while preserving explicit native group and node references.
        normalize_target(action).unwrap_or(default_target)
    };
    if typ != "dst-port" {
        if parts.len() != 1 {
            return Err("Unexpected extra rule fields".into());
        }
        let mut rule = build_rule(typ, parts[0], target)?;
        rule.source = source;
        return Ok(vec![rule]);
    }
    let mut rules = Vec::new();
    for value in parts.iter().flat_map(|part| part.split('/')) {
        if rules.len() == remaining {
            return Err("一次最多导入 32768 条规则".into());
        }
        let mut rule = build_rule(typ, value.trim(), target)?;
        rule.source.clone_from(&source);
        rules.push(rule);
    }
    Ok(rules)
}

fn is_port_list(s: &str) -> bool {
    s.bytes()
        .all(|c| c.is_ascii_digit() || matches!(c, b'/' | b'-'))
}

fn parse_typed_left(left: &str, target: &str) -> Result<RoutingRule, String> {
    if let Some((typ, pat)) = left.split_once(':')
        && let Some(typ) = known_rule_type(typ)
    {
        return build_rule(typ, pat.trim(), target);
    }
    let mut words = left.split_whitespace();
    if let Some(typ) = words.next().and_then(known_rule_type) {
        return build_rule(typ, words.next().unwrap_or("*"), target);
    }
    Err(format!("Cannot parse typed rule '{left}'"))
}

fn auto_detect(value: &str, target: &str, provider: bool) -> Result<RoutingRule, String> {
    let value = value.trim();
    if let Ok(ip) = value.parse::<std::net::IpAddr>() {
        let prefix = if ip.is_ipv4() { 32 } else { 128 };
        return build_rule("ip-cidr", &format!("{ip}/{prefix}"), target);
    }
    if value.contains('/') {
        return build_rule("ip-cidr", value, target)
            .map_err(|e| format!("Unrecognized pattern '{value}': {e}"));
    }
    if let Some(base) = value.strip_prefix("+.")
        && !base.contains('*')
    {
        if base.starts_with('.') {
            return Err("Invalid domain suffix".into());
        }
        return build_rule("domain-suffix", base, target);
    }
    if value.contains('*') || value.starts_with('.') {
        return build_rule("domain-pattern", value, target);
    }
    // Domain providers list exact hosts. Preserve Sockrocket's long-standing
    // suffix default for plain text lists without a provider wrapper.
    build_rule(
        if provider { "domain" } else { "domain-suffix" },
        value,
        target,
    )
}

fn build_rule(rule_type: &str, pattern: &str, target: &str) -> Result<RoutingRule, String> {
    let rule_type = if rule_type == "ip-cidr6" {
        if !pattern
            .split('/')
            .next()
            .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
        {
            return Err("IP-CIDR6 requires an IPv6 network".into());
        }
        "ip-cidr"
    } else {
        rule_type
    };
    let pattern = normalize_rule_pattern(rule_type, pattern)?;
    Ok(RoutingRule {
        remote_id: None,
        source: String::new(),
        name: String::new(),
        group: String::new(),
        rule_type: rule_type.into(),
        pattern,
        target: target.to_string(),
        enabled: true,
        priority: 0,
    })
}

fn normalize_rule_pattern(rule_type: &str, pattern: &str) -> Result<String, String> {
    Ok(match rule_type {
        "match" => "*".to_string(),
        "geoip" => {
            let p = pattern.trim();
            if p.eq_ignore_ascii_case("PRIVATE")
                || (p.len() == 2 && p.chars().all(|c| c.is_ascii_alphabetic()))
            {
                p.to_uppercase()
            } else {
                return Err(format!("Invalid GeoIP code '{pattern}'"));
            }
        }
        "ip-cidr" => normalize_cidr(pattern)?,
        "domain" | "domain-suffix" => normalize_domain(pattern)?,
        "domain-wildcard" | "domain-pattern" => normalize_domain_pattern(rule_type, pattern)?,
        "domain-set" => domain_set_members(pattern)
            .map(|member| {
                member.map(|(suffix, name)| if suffix { format!("+.{name}") } else { name })
            })
            .collect::<Result<Vec<_>, _>>()?
            .join("|"),
        "domain-keyword" => {
            let s = pattern.trim().to_lowercase();
            if s.is_empty() || s.contains('#') || s.chars().any(char::is_whitespace) {
                return Err("Keyword must be non-empty without spaces or #".into());
            }
            s
        }
        "dst-port" => {
            let s = pattern.trim();
            if !valid_port_pattern(s) {
                return Err(format!("Invalid port '{pattern}' (e.g. 443 or 1000-2000)"));
            }
            s.to_string()
        }
        other => return Err(format!("Unsupported rule type '{other}'")),
    })
}

fn known_rule_type(s: &str) -> Option<&'static str> {
    Some(match s.to_ascii_lowercase().as_str() {
        "domain" => "domain",
        "domain-set" => "domain-set",
        "domain-wildcard" => "domain-wildcard",
        "domain-pattern" => "domain-pattern",
        "domain-suffix" | "domain_suffix" | "domainsuffix" => "domain-suffix",
        "domain-keyword" | "domain_keyword" | "domainkeyword" => "domain-keyword",
        "ip-cidr" | "ip_cidr" | "ipcidr" => "ip-cidr",
        "ip-cidr6" => "ip-cidr6",
        "geoip" => "geoip",
        "dst-port" | "dst_port" | "port" => "dst-port",
        "match" | "final" => "match",
        _ => return None,
    })
}

fn normalize_target(s: &str) -> Option<&str> {
    if s.starts_with("group:") && super::group::valid_group_name(&s[6..]) {
        return Some(s);
    }
    if super::group::node_target_id(s).is_some() {
        return Some(s);
    }
    match s.trim().to_ascii_lowercase().as_str() {
        "direct" | "dir" => Some("direct"),
        "proxy" | "proxied" => Some("proxy"),
        "reject" | "reject-drop" | "block" | "deny" => Some("reject"),
        _ => None,
    }
}

fn export_type(t: &str) -> &'static str {
    match t {
        "domain" => "DOMAIN",
        "domain-set" => "DOMAIN-SET",
        "domain-wildcard" => "DOMAIN-WILDCARD",
        "domain-pattern" => "DOMAIN-PATTERN",
        "domain-suffix" => "DOMAIN-SUFFIX",
        "domain-keyword" => "DOMAIN-KEYWORD",
        "ip-cidr" => "IP-CIDR",
        "geoip" => "GEOIP",
        "dst-port" | "port" => "DST-PORT",
        "match" | "final" => "MATCH",
        _ => "DOMAIN-SUFFIX",
    }
}

fn export_target(t: &str) -> &str {
    if t.starts_with("group:") || super::group::node_target_id(t).is_some() {
        return t;
    }
    match t {
        "direct" => "DIRECT",
        "reject" => "REJECT",
        _ => "PROXY",
    }
}

pub(crate) const DOMAIN_SET_SIZE: usize = 4096;

pub(crate) fn domain_set_members(
    pattern: &str,
) -> impl Iterator<Item = Result<(bool, String), String>> + '_ {
    pattern.split('|').enumerate().map(|(i, member)| {
        let suffix = member.starts_with("+.");
        let name = member.strip_prefix("+.").unwrap_or(member);
        if name.is_empty() || name.starts_with('.') || i >= DOMAIN_SET_SIZE {
            return Err("Invalid domain set member or too many domains".into());
        }
        Ok((suffix, normalize_domain(name)?))
    })
}

/// DOMAIN-WILDCARD uses character globs. A provider star instead consumes
/// one whole label, and leading "." / "+." carry distinct apex semantics.
pub(crate) fn normalize_domain_pattern(kind: &str, pattern: &str) -> Result<String, String> {
    let pattern = pattern.trim();
    let pattern = pattern.strip_suffix('.').unwrap_or(pattern);
    let prefix = if kind == "domain-pattern" && pattern.starts_with("+.") {
        "+."
    } else if kind == "domain-pattern" && pattern.starts_with('.') {
        "."
    } else {
        ""
    };
    let mut normalized = prefix.to_owned();
    for (i, label) in pattern[prefix.len()..].split('.').enumerate() {
        if i > 0 {
            normalized.push('.');
        }
        if label.is_empty() || label.len() > 253 {
            return Err("Invalid wildcard domain".into());
        }
        if label.contains(['*', '?']) {
            if (kind == "domain-pattern" && label != "*")
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'*' | b'?'))
            {
                return Err("Invalid wildcard label".into());
            }
            normalized.push_str(&label.to_ascii_lowercase());
        } else {
            let name = normalize_domain(label)?;
            if name.len() > 63 || name.contains('.') {
                return Err("Invalid domain label".into());
            }
            normalized.push_str(&name);
        }
    }
    if normalized.len() > 253 + prefix.len() {
        return Err("Wildcard domain too long".into());
    }
    Ok(normalized)
}

fn normalize_domain(pattern: &str) -> Result<String, String> {
    let domain = pattern.trim().trim_start_matches('.');
    let mut s = domain.strip_suffix('.').unwrap_or(domain).to_lowercase();
    if !s.is_ascii() {
        s = match url::Host::parse(&s) {
            Ok(url::Host::Domain(domain)) => domain,
            _ => return Err(format!("Invalid domain '{pattern}'")),
        };
    }
    if !looks_like_domain(&s) {
        return Err(format!("Invalid domain '{pattern}'"));
    }
    Ok(s)
}

fn looks_like_domain(s: &str) -> bool {
    let s = s.trim().trim_start_matches('.');
    if s.is_empty() || s.len() > 253 {
        return false;
    }
    if s.starts_with('-') || s.ends_with('-') || s.starts_with('.') || s.ends_with('.') {
        return false;
    }
    if !s.contains('.') {
        // Allow single-label keywords used as suffixes (e.g. "cn") — still ok as domain-suffix.
        return s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn looks_like_cidr(s: &str) -> bool {
    s.contains('/') && normalize_cidr(s).is_ok()
}

fn normalize_cidr(s: &str) -> Result<String, String> {
    let (addr, prefix) = s
        .split_once('/')
        .ok_or_else(|| format!("CIDR needs a prefix (e.g. {s}/32)"))?;
    let ip: std::net::IpAddr = addr
        .parse()
        .map_err(|_| format!("Invalid IP address '{addr}'"))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let n: u8 = prefix
        .parse()
        .map_err(|_| format!("Invalid prefix '{prefix}'"))?;
    if n > max {
        return Err(format!("Prefix length must be 0-{max}"));
    }
    Ok(format!("{addr}/{n}"))
}

fn valid_port_pattern(s: &str) -> bool {
    if let Some((a, b)) = s.split_once('-') {
        let (Ok(min), Ok(max)) = (a.parse::<u16>(), b.parse::<u16>()) else {
            return false;
        };
        return min > 0 && min <= max;
    }
    s.parse::<u16>().is_ok_and(|port| port > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_domains_round_trip_with_exact_and_suffix_semantics() {
        use crate::router::{RouteAction, Router, RuleSet};
        let rule =
            make_typed_rule("domain-set", "API.Example.|+.例子.测试", "direct", "CN").unwrap();
        let text = format_rule_clash_line(&rule);
        let parsed = parse_batch_rules_in_group(&text, "proxy", "CN");
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.rules.len(), 1);
        assert_eq!(parsed.rules[0].pattern, rule.pattern);
        let router = Router::new(RuleSet::from_config(&parsed.rules));
        for host in [
            "api.example",
            "API.EXAMPLE.",
            "xn--fsqu00a.xn--0zwm56d",
            "sub.xn--fsqu00a.xn--0zwm56d",
        ] {
            assert_eq!(router.route(host, 443), RouteAction::Direct);
        }
        assert_eq!(router.route("sub.api.example", 443), RouteAction::Proxy);
        assert!(
            make_typed_rule("domain-set", "api.example||+.other.example", "direct", "CN").is_err()
        );
    }

    #[test]
    fn packed_and_plain_domains_skip_duplicate_members_in_the_same_group() {
        let parse = |text| parse_batch_rules_in_group(text, "proxy", "CN").rules;
        let mut existing = parse("DOMAIN-SUFFIX,old.test,REJECT");
        let packed = parse("DOMAIN-SET,+.old.test|+.new.test|exact.test,DIRECT");
        merge_batch_rules(&mut existing, packed, BatchConflict::Skip);
        assert_eq!(existing[0].pattern, "+.new.test|exact.test");
        assert_eq!(existing[1].target, "reject");
        let added = merge_batch_rules(
            &mut existing,
            parse("DOMAIN,exact.test,PROXY\nDOMAIN,new.test,PROXY"),
            BatchConflict::Skip,
        );
        assert_eq!((added.added, added.skipped), (1, 1));
    }

    #[test]
    fn import_conflicts_are_local_to_group_source_and_match_kind() {
        let mut rules = parse_batch_rules(
            "DOMAIN,example.test,DIRECT\n# @group A\nDOMAIN,example.test,PROXY",
            "direct",
        )
        .rules;
        let batch = parse_batch_rules_in_group(
            "DOMAIN,EXAMPLE.test.,REJECT\nDOMAIN-SUFFIX,example.test,PROXY\n\
             SOURCE,192.0.2.1,DOMAIN,example.test,DIRECT\n\
             # @group B\nDOMAIN,example.test,DIRECT\nDOMAIN,example.test,REJECT",
            "direct",
            " A ",
        )
        .rules;
        let stats = merge_batch_rules(&mut rules, batch.clone(), BatchConflict::Skip);
        assert_eq!((stats.added, stats.skipped), (3, 2));
        assert_eq!(rules.iter().filter(|r| r.group == "A").count(), 3);
        assert_eq!(
            rules.iter().find(|r| r.group == "B").unwrap().target,
            "reject"
        );
        let stats = merge_batch_rules(&mut rules, batch.clone(), BatchConflict::Replace);
        assert_eq!((stats.added, stats.replaced, stats.skipped), (0, 2, 3));
        assert_eq!(rules.len(), 5);
        assert_eq!(
            rules.iter().find(|r| r.group.is_empty()).unwrap().target,
            "direct"
        );
        assert_eq!(
            rules.iter().find(|r| r.group == "B").unwrap().target,
            "direct"
        );
        let before = serde_yaml::to_string(&rules).unwrap();
        let stats = merge_batch_rules(&mut rules, batch, BatchConflict::Replace);
        assert_eq!((stats.added, stats.replaced, stats.skipped), (0, 0, 5));
        assert_eq!(serde_yaml::to_string(&rules).unwrap(), before);
    }

    #[test]
    fn skip_handles_interleaved_groups_partial_reimports_and_legacy_sources() {
        let parse = |text| parse_batch_rules_in_group(text, "proxy", "A").rules;
        let mut rules =
            parse("DOMAIN,a.test\n# @group B\nDOMAIN,b.test\n# @group A\nDOMAIN,c.test");
        let stats = merge_batch_rules(
            &mut rules,
            parse("DOMAIN,a.test\nDOMAIN,c.test"),
            BatchConflict::Skip,
        );
        assert_eq!(stats.skipped, 2);
        let stats = merge_batch_rules(
            &mut rules,
            parse("DOMAIN,a.test\nDOMAIN,b.test"),
            BatchConflict::Skip,
        );
        assert_eq!((stats.added, stats.skipped), (1, 1));
        assert_eq!(rules[0].group, "A");
        assert_eq!(rules[0].pattern, "b.test");
        rules[0].source = "192.0.2.1".into();
        rules[0].pattern = "B.TEST.".into();
        let batch = parse("SOURCE,192.0.2.1/32,DOMAIN,b.test,DIRECT\nDOMAIN,b.test");
        let stats = merge_batch_rules(&mut rules, batch, BatchConflict::Skip);
        assert_eq!((stats.added, stats.skipped), (1, 1));
        assert!(rules[0].source.is_empty());
    }

    #[test]
    fn replace_preserves_other_groups_and_unmatched_packed_members() {
        let mut old =
            make_typed_rule("domain-set", "a.test|+.b.test|c.test", "direct", "A").unwrap();
        old.priority = 17;
        old.remote_id = Some(23);
        old.name = "keep".into();
        old.enabled = false;
        let mut other = old.clone();
        other.group = "B".into();
        let mut rules = vec![old, other];
        let import = parse_batch_rules_in_group(
            "DOMAIN-SUFFIX,b.test,REJECT\nDOMAIN,b.test,PROXY",
            "proxy",
            "A",
        )
        .rules;
        let stats = merge_batch_rules(
            &mut rules,
            import.clone(),
            BatchConflict::ReplaceKeepPriority,
        );
        assert_eq!((stats.added, stats.replaced, stats.skipped), (1, 1, 0));
        let find = |group: &str, pattern: &str| {
            rules
                .iter()
                .find(|r| r.group == group && r.pattern.split('|').any(|v| v == pattern))
                .unwrap()
        };
        for row in [
            find("A", "a.test"),
            find("A", "c.test"),
            find("B", "+.b.test"),
        ] {
            assert!(!row.enabled);
            assert_eq!(row.target, "direct");
            assert_eq!(row.priority, 17);
            assert_eq!(row.remote_id, Some(23));
            assert_eq!(row.name, "keep");
        }
        let changed = find("A", "+.b.test");
        assert!(changed.enabled);
        assert_eq!(changed.target, "reject");
        assert_eq!(changed.remote_id, None);
        assert_eq!(changed.name, "keep");
        assert_eq!(changed.priority, 17);
        assert_eq!(find("A", "b.test").priority, 0);
        let stats = merge_batch_rules(&mut rules, import, BatchConflict::ReplaceKeepPriority);
        assert_eq!(stats.skipped, 2);
    }

    #[test]
    fn packed_replace_updates_plain_and_packed_matches_without_double_counting() {
        let parse = |text| parse_batch_rules_in_group(text, "direct", "Media").rules;
        let mut rules = parse("DOMAIN-SET,a.test|b.test,DIRECT\nDOMAIN,c.test,DIRECT");
        let batch = parse("DOMAIN-SET,a.test|c.test|d.test|d.test,PROXY");
        let stats = merge_batch_rules(&mut rules, batch.clone(), BatchConflict::Replace);
        assert_eq!((stats.added, stats.replaced, stats.skipped), (1, 0, 0));
        assert_eq!(rules.iter().flat_map(members).count(), 4);
        for r in &rules {
            assert_eq!(
                r.target,
                if r.pattern == "b.test" {
                    "direct"
                } else {
                    "proxy"
                }
            );
        }
        let stats = merge_batch_rules(&mut rules, batch, BatchConflict::Replace);
        assert_eq!(stats.skipped, 1);
        assert_eq!(rules.iter().flat_map(members).count(), 4);
    }

    #[test]
    fn replace_preserves_order_when_priority_changes_among_new_peers() {
        let mut existing = parse_batch_rules("a.test\nb.test", "proxy").rules;
        existing[0].priority = 10;
        let incoming = parse_batch_rules("a.test\nx.test", "direct").rules;
        merge_batch_rules(&mut existing, incoming, BatchConflict::Replace);
        assert_eq!(
            existing
                .iter()
                .map(|r| r.pattern.as_str())
                .collect::<Vec<_>>(),
            ["a.test", "x.test", "b.test"]
        );
    }

    #[test]
    fn large_replace_is_idempotent_and_keeps_first_and_last_lines_in_order() {
        let batch: Vec<_> = (0..8192)
            .map(|i| make_typed_rule("domain", &format!("s{i}.test"), "proxy", "A").unwrap())
            .collect();
        let mut rules = Vec::new();
        let stats = merge_batch_rules(&mut rules, batch.clone(), BatchConflict::Replace);
        assert_eq!(stats.added, batch.len());
        assert_eq!(rules[0].pattern, "s0.test");
        assert_eq!(rules.last().unwrap().pattern, "s8191.test");
        let stats = merge_batch_rules(&mut rules, batch, BatchConflict::Replace);
        assert_eq!(stats.skipped, 8192);
        assert_eq!(rules.len(), 8192);
    }

    #[test]
    fn csv_lists_inherit_selected_exit_and_normalize_idn() {
        let node = format!("node:{}", "a".repeat(64));
        for target in ["direct", "group:Japan", node.as_str()] {
            let parsed = parse_batch_rules_in_group(
                "# comment\nDOMAIN,example.invalid\nDOMAIN-SUFFIX,media.invalid\nIP-CIDR,192.0.2.0/24,no-resolve\nSOURCE,192.0.2.8,DOMAIN,device.invalid\nDOMAIN,explicit.invalid,REJECT\nDOMAIN,hgemby.帝acg.xyz",
                target,
                "Emby",
            );
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            assert!(parsed.rules[..4].iter().all(|r| r.target == target));
            assert_eq!(parsed.rules[4].target, "reject");
            assert!(parsed.rules[5].pattern.is_ascii());
            assert!(parsed.rules[5].pattern.contains("xn--"));
            assert!(parsed.rules.iter().all(|r| r.group == "Emby"));
        }
    }

    #[test]
    fn parses_plain_domains_and_cidrs() {
        let r = parse_batch_rules("example.com\n10.0.0.0/8\n1.2.3.4\n# comment\n", "proxy");
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.rules.len(), 3);
        assert_eq!(r.rules[0].rule_type, "domain-suffix");
        assert_eq!(r.rules[0].pattern, "example.com");
        assert_eq!(r.rules[0].target, "proxy");
        assert_eq!(r.rules[1].rule_type, "ip-cidr");
        assert_eq!(r.rules[1].pattern, "10.0.0.0/8");
        assert_eq!(r.rules[2].pattern, "1.2.3.4/32");
    }

    #[test]
    fn aliases_and_invalid_types_keep_their_import_behavior() {
        let parsed = parse_batch_rules(
            "## @GrOuP 香港\nPoRt, ,443,,DiR # web\nIp_Cidr 192.0.2.0/024 direct\nFiNaL -> proxy\n192.0.2.0/33\nother,example.com,DIRECT",
            "proxy",
        );
        assert_eq!(parsed.rules.len(), 3);
        assert!(parsed.rules.iter().all(|r| r.group == "香港"));
        assert_eq!(parsed.rules[0].rule_type, "dst-port");
        assert_eq!(parsed.rules[0].name, "web");
        assert_eq!(parsed.rules[0].target, "direct");
        assert_eq!(parsed.rules[1].pattern, "192.0.2.0/24");
        assert_eq!(parsed.rules[2].rule_type, "match");
        assert_eq!(parsed.errors.len(), 2);
        assert_eq!(parsed.errors[0].line, 5);
        assert!(parsed.errors[0].message.starts_with("Unrecognized pattern"));
        assert_eq!(parsed.errors[1].message, "Unknown rule type 'other'");
        let rule = make_typed_rule("other", "example.com", "direct", "").unwrap();
        assert_eq!(rule.rule_type, "domain-suffix");
    }

    #[test]
    fn parses_clash_and_reports_bad_lines() {
        let r = parse_batch_rules(
            "DOMAIN-SUFFIX,google.com,DIRECT\nMATCH,PROXY\n@@@\nGEOIP,CN,DIRECT\n",
            "proxy",
        );
        assert_eq!(r.rules.len(), 3);
        assert_eq!(r.errors.len(), 1);
        assert_eq!(r.errors[0].line, 3);
        assert_eq!(r.rules[0].target, "direct");
        assert_eq!(r.rules[1].rule_type, "match");
        assert_eq!(r.rules[2].rule_type, "geoip");
        assert_eq!(r.rules[2].pattern, "CN");
        let named = parse_batch_rules(
            "DOMAIN-SUFFIX,netflix.com,Netflix\nDOMAIN-SUFFIX,video.example,group:Video\nDOMAIN,direct.example,DIRECT\n",
            "proxy",
        );
        assert!(named.errors.is_empty(), "{:?}", named.errors);
        assert_eq!(named.rules[0].target, "proxy");
        assert_eq!(named.rules[1].target, "group:Video");
        assert_eq!(named.rules[2].target, "direct");
    }

    #[test]
    fn large_import_merge_preserves_priority_order_and_group_identity() {
        let mut existing = parse_batch_rules("old.test\nkept.test\nglobal.test", "proxy").rules;
        existing[0].priority = 20;
        // Existing configurations can contain manually reordered priorities.
        existing[2].priority = 10;
        let mut incoming = parse_batch_rules_in_group(
            "first.test\nexisting.test\nold.test\nlast.test\nexisting.test",
            "direct",
            "Imported",
        )
        .rules;
        incoming[0].priority = 20;
        incoming[1].target = "reject".into();
        incoming[2].priority = 5;
        let result = merge_batch_rules(&mut existing, incoming, BatchConflict::Skip);
        assert_eq!((result.added, result.skipped), (4, 1));
        assert_eq!(
            existing
                .iter()
                .map(|r| r.pattern.as_str())
                .collect::<Vec<_>>(),
            [
                "first.test",
                "old.test",
                "old.test",
                "last.test",
                "existing.test",
                "kept.test",
                "global.test"
            ]
        );
        assert_eq!(existing[4].target, "direct");
    }

    #[test]
    fn merge_skips_duplicates() {
        let mut existing = vec![RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: String::new(),
            rule_type: "domain-suffix".into(),
            pattern: "a.com".into(),
            target: "direct".into(),
            enabled: true,
            priority: 1,
        }];
        let incoming = parse_batch_rules("a.com\nb.com\n", "proxy").rules;
        let stats = merge_batch_rules(&mut existing, incoming, BatchConflict::Skip);
        assert_eq!(stats.added, 1);
        assert_eq!(stats.skipped, 1);
        assert_eq!(existing.len(), 2);
        assert!(existing.iter().any(|r| r.pattern == "b.com"));
        assert_eq!(
            existing
                .iter()
                .find(|r| r.pattern == "a.com")
                .unwrap()
                .target,
            "direct"
        );
    }

    #[test]
    fn parses_trailing_name_comment() {
        let r = parse_batch_rules(
            "DOMAIN-SUFFIX,futunn.com,PROXY  # Futu\nexample.com # My App\n",
            "proxy",
        );
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.rules[0].name, "Futu");
        assert_eq!(r.rules[1].name, "My App");
        assert_eq!(r.rules[1].pattern, "example.com");
    }

    #[test]
    fn format_clash_line_variants() {
        let domain = RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: String::new(),
            rule_type: "geoip".into(),
            pattern: "CN".into(),
            target: "direct".into(),
            enabled: true,
            priority: 0,
        };
        assert_eq!(format_rule_clash_line(&domain), "GEOIP,CN,DIRECT");
        let fin = RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: String::new(),
            rule_type: "match".into(),
            pattern: "*".into(),
            target: "proxy".into(),
            enabled: true,
            priority: 0,
        };
        assert_eq!(format_rule_clash_line(&fin), "MATCH,PROXY");
    }

    #[test]
    fn export_roundtrip_clash() {
        let rules = vec![
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "x.com".into(),
                target: "proxy".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "match".into(),
                pattern: "*".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
        ];
        let text = format_rules_export(&rules);
        let parsed = parse_batch_rules(&text, "proxy");
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.rules.len(), 2);
        assert_eq!(parsed.rules[0].pattern, "x.com");
        assert_eq!(parsed.rules[1].rule_type, "match");
        assert_eq!(parsed.rules[1].target, "direct");
    }

    #[test]
    fn strict_paste_never_turns_unknown_selectors_into_domains() {
        for line in [
            "GEOSITE,cn,DIRECT",
            "UNKNOWN,example.org,PROXY",
            "bad,cn,REJECT",
            "TYPO,example.org,Other",
            "SRC-IP-CIDR,192.0.2.0/24,DIRECT",
        ] {
            let parsed = parse_rule_input(line, "domain-suffix", "direct", "G");
            assert_eq!(parsed.errors.len(), 1, "{line}");
            assert!(parsed.rules.is_empty());
        }
        assert_eq!(
            parse_rule_input("cn,us,jp", "geoip", "direct", "G")
                .rules
                .len(),
            3
        );
        assert_eq!(
            parse_rule_input("a.b, c.d", "domain", "direct", "G")
                .rules
                .len(),
            2
        );
        let large = format!(
            "DST-PORT,{}443,DIRECT # {}",
            "80/".repeat(1000),
            "a".repeat(9000)
        );
        assert!(!parse_batch_rules(&large, "proxy").errors.is_empty());
    }

    #[test]
    fn typed_bulk_paste_in_group() {
        let r = parse_typed_patterns(
            "google.com\nfacebook.com, x.com\n# skip\n",
            "domain-suffix",
            "proxy",
            "跨境",
        );
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.rules.len(), 3);
        assert!(r.rules.iter().all(|x| x.group == "跨境"));
        assert!(r.rules.iter().all(|x| x.rule_type == "domain-suffix"));
        assert_eq!(r.rules[2].pattern, "x.com");
        assert!(rule_type_supports_bulk("domain-suffix"));
        assert!(rule_type_supports_bulk("geoip"));
        let geo = parse_typed_patterns("CN\nUS JP\nHK,TW\n", "geoip", "direct", "地区");
        assert!(geo.errors.is_empty(), "{:?}", geo.errors);
        assert_eq!(geo.rules.len(), 5);
        assert_eq!(geo.rules[0].pattern, "CN");
        assert_eq!(geo.rules[1].pattern, "US");
        assert_eq!(geo.rules[4].pattern, "TW");
    }

    #[test]
    fn single_add_path_matches_gui() {
        // Mirrors GUI single-add: type + one pattern + group + target.
        let r = make_typed_rule("domain-suffix", "google.com", "proxy", "跨境").unwrap();
        assert_eq!(r.rule_type, "domain-suffix");
        assert_eq!(r.pattern, "google.com");
        assert_eq!(r.target, "proxy");
        assert_eq!(r.group, "跨境");
        assert!(r.enabled);

        let geo = make_typed_rule("geoip", "cn", "direct", "").unwrap();
        assert_eq!(geo.pattern, "CN");
        assert_eq!(geo.target, "direct");

        let port = make_typed_rule("dst-port", "443", "reject", "ports").unwrap();
        assert_eq!(port.pattern, "443");
        assert_eq!(port.group, "ports");

        assert!(make_typed_rule("domain-suffix", "", "proxy", "").is_err());
        assert!(make_typed_rule("geoip", "USA", "proxy", "").is_err());
    }

    #[test]
    fn merge_single_add_into_list() {
        let mut rules = Vec::new();
        let incoming = vec![
            make_typed_rule("domain-suffix", "a.com", "proxy", "G").unwrap(),
            make_typed_rule("domain-suffix", "b.com", "direct", "G").unwrap(),
        ];
        let stats = merge_batch_rules(&mut rules, incoming, BatchConflict::Skip);
        assert_eq!(stats.added, 2);
        assert_eq!(rules.len(), 2);
        // duplicate skipped
        let again = vec![make_typed_rule("domain-suffix", "a.com", "reject", "G").unwrap()];
        let stats = merge_batch_rules(&mut rules, again, BatchConflict::Skip);
        assert_eq!(stats.skipped, 1);
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules.iter().find(|r| r.pattern == "a.com").unwrap().target,
            "proxy"
        );
    }
}
