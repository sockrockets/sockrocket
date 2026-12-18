//! Named rule group bindings and editor operations.

use crate::config::model::{DeviceRuleGroup, RoutingRule};
use std::collections::{HashMap, VecDeque};

/// How unassigned clients use each global destination member. Legacy files
/// implicitly include other named groups alongside their saved bindings.
pub(crate) struct GlobalRuleBindings<'a> {
    explicit: bool,
    links: HashMap<&'a str, &'a DeviceRuleGroup>,
}

impl<'a> GlobalRuleBindings<'a> {
    pub(crate) fn new(links: &'a [DeviceRuleGroup], explicit: bool) -> Self {
        Self {
            explicit,
            links: links
                .iter()
                .filter(|link| link.source.is_empty())
                .map(|link| (link.group.as_str(), link))
                .collect(),
        }
    }

    pub(crate) fn outlet(&self, member: &'a RoutingRule) -> Option<(u16, &'a str)> {
        let group = member.group.trim();
        if let Some(link) = self.links.get(group) {
            let target = if link.target.is_empty() {
                &member.target
            } else {
                &link.target
            };
            Some((link.priority, target))
        } else if group.is_empty() || !self.explicit {
            Some((0, &member.target))
        } else {
            None
        }
    }
}

/// One display bucket: group label + indices into the flat `rules` vec.
#[derive(Debug, Clone)]
pub struct RuleGroupView {
    /// Empty string means ungrouped.
    pub name: String,
    pub indices: Vec<usize>,
}

/// Partition rules into groups in first-seen order; ungrouped last.
pub fn group_rules_for_display(rules: &[RoutingRule]) -> Vec<RuleGroupView> {
    let mut named: Vec<RuleGroupView> = Vec::new();
    let mut ungrouped: Vec<usize> = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let g = r.group.trim();
        if g.is_empty() {
            ungrouped.push(i);
            continue;
        }
        if let Some(bucket) = named.iter_mut().find(|b| b.name == g) {
            bucket.indices.push(i);
        } else {
            named.push(RuleGroupView {
                name: g.to_string(),
                indices: vec![i],
            });
        }
    }
    if !ungrouped.is_empty() {
        named.push(RuleGroupView {
            name: String::new(),
            indices: ungrouped,
        });
    }
    named
}

/// True when `rule_group` belongs to the display bucket `want` (empty = ungrouped).
pub fn same_rule_group(rule_group: &str, want: &str) -> bool {
    rule_group.trim() == want.trim()
}

/// What the proxy-like rules in a display group currently share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupOutlet {
    /// Every proxy-like rule uses this target.
    Shared(String),
    /// Proxy-like rules point at more than one exit.
    Mixed,
    /// The group has rules, but none of them dial a proxy.
    Unset,
}

fn proxy_like(target: &str) -> bool {
    crate::config::group::is_proxy_target(target)
}

fn selectable_outlet(outlet: &str) -> bool {
    outlet == "proxy"
        || outlet
            .strip_prefix("group:")
            .is_some_and(crate::config::group::valid_group_name)
        || crate::config::group::node_target_id(outlet).is_some()
}

/// The shared proxy exit for `group`, ignoring direct and reject members.
pub fn group_outlet(rules: &[RoutingRule], group: &str) -> GroupOutlet {
    let mut shared = None;
    let mut any = false;
    for rule in rules
        .iter()
        .filter(|rule| same_rule_group(&rule.group, group) && proxy_like(&rule.target))
    {
        any = true;
        match &shared {
            None => shared = Some(rule.target.clone()),
            Some(current) if current != &rule.target => return GroupOutlet::Mixed,
            _ => {}
        }
    }
    if any {
        GroupOutlet::Shared(shared.unwrap_or_else(|| "proxy".into()))
    } else {
        GroupOutlet::Unset
    }
}

/// Point a display group's proxy rules at `outlet`.
///
/// Direct and reject rules stay put when the group already has a proxy rule.
/// A group that is only direct or reject is rewritten, because that is the
/// explicit choice of an exit for the whole group. Returns how many targets changed.
pub fn assign_group_outlet(
    rules: &mut [RoutingRule],
    group: &str,
    outlet: &str,
) -> Result<usize, &'static str> {
    if !selectable_outlet(outlet) {
        return Err("group outlet must be the global node, one node, or a proxy group");
    }
    let has_proxy = rules
        .iter()
        .any(|rule| same_rule_group(&rule.group, group) && proxy_like(&rule.target));
    let mut seen = 0usize;
    let mut changed = 0usize;
    for rule in rules
        .iter_mut()
        .filter(|rule| same_rule_group(&rule.group, group))
    {
        if has_proxy && !proxy_like(&rule.target) {
            continue;
        }
        seen += 1;
        if rule.target != outlet {
            rule.target = outlet.to_string();
            changed += 1;
        }
    }
    if seen == 0 {
        return Err("no rules in that group");
    }
    Ok(changed)
}

/// Indices of every rule in `group` (empty name = ungrouped).
pub fn group_member_indices(rules: &[RoutingRule], group: &str) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, r)| same_rule_group(&r.group, group))
        .map(|(i, _)| i)
        .collect()
}

/// Shared fields of a group, taken from its members.
#[derive(Debug, Clone)]
pub struct RuleGroupSnapshot {
    pub rule_type: String,
    pub target: String,
    pub priority: i32,
    /// True only when every member is enabled.
    pub enabled: bool,
    pub patterns: Vec<String>,
    /// Members do not all share `rule_type`.
    pub mixed_type: bool,
}

/// Snapshot a group for editing it as one unit. `None` when the group is empty.
pub fn snapshot_rule_group(rules: &[RoutingRule], group: &str) -> Option<RuleGroupSnapshot> {
    let members: Vec<&RoutingRule> = rules
        .iter()
        .filter(|r| same_rule_group(&r.group, group))
        .collect();
    let first = *members.first()?;
    let mixed_type = members.iter().any(|r| r.rule_type != first.rule_type);
    Some(RuleGroupSnapshot {
        rule_type: first.rule_type.clone(),
        target: first.target.clone(),
        priority: first.priority,
        enabled: members.iter().all(|r| r.enabled),
        patterns: members.iter().map(|r| r.pattern.clone()).collect(),
        mixed_type,
    })
}

/// Replace the supplied group without moving its members ahead of other groups.
pub fn replace_rule_group(
    rules: &mut Vec<RoutingRule>,
    old_group: &str,
    incoming: Vec<RoutingRule>,
) -> Result<usize, String> {
    replace_rule_group_where(rules, old_group, incoming, |_| true)
}

pub fn replace_rule_group_where(
    rules: &mut Vec<RoutingRule>,
    old_group: &str,
    incoming: Vec<RoutingRule>,
    include: impl Fn(&RoutingRule) -> bool,
) -> Result<usize, String> {
    replace_group(rules, old_group, incoming, include, |_, _| {})
}

/// Text editors omit flags and priorities. Recover them before resolving
/// duplicates, unless the user explicitly changed them for the whole group.
pub fn save_rule_group_edits(
    rules: &mut Vec<RoutingRule>,
    old_group: &str,
    incoming: Vec<RoutingRule>,
    include: impl Fn(&RoutingRule) -> bool,
    enabled: Option<bool>,
    priority: Option<i32>,
) -> Result<usize, String> {
    replace_group(rules, old_group, incoming, include, |row, old| {
        row.enabled = enabled.unwrap_or_else(|| old.map_or(row.enabled, |r| r.enabled));
        row.priority = priority.unwrap_or_else(|| old.map_or(row.priority, |r| r.priority));
        if let Some(old) = old {
            if row.name.is_empty() {
                row.name.clone_from(&old.name);
            }
            // A manually changed exit must survive the next remote refresh.
            if row.remote_id.is_none() && row.target == old.target {
                row.remote_id = old.remote_id;
            }
        }
    })
}

// Match before shrinking DOMAIN-SETs. A legacy file can contain several
// actions for the same match, even repeated rows with different priorities.
fn match_editor_rows(
    rules: &[RoutingRule],
    slots: &[usize],
    incoming: &[RoutingRule],
) -> Vec<Option<usize>> {
    use super::rules_batch::editor_key;
    let mut first = HashMap::with_capacity(slots.len());
    let mut variants = HashMap::new();
    for (i, &pos) in slots.iter().enumerate() {
        let rule = &rules[pos];
        let key = editor_key(rule);
        let initial = *first.entry(key.clone()).or_insert(i);
        if initial != i {
            let target = rules[slots[initial]].target.as_str();
            variants
                .entry((key.clone(), target))
                .or_insert_with(|| VecDeque::from([initial]));
            variants
                .entry((key, rule.target.as_str()))
                .or_default()
                .push_back(i);
        }
    }
    incoming
        .iter()
        .map(|row| {
            let key = editor_key(row);
            let initial = first.get(&key).copied();
            variants
                .get_mut(&(key, row.target.as_str()))
                .and_then(VecDeque::pop_front)
                .or(initial)
        })
        .collect()
}

// Fill gaps up to the next unchanged row. New lines that do not fit share
// that row's slot. An explicit reorder instead uses the old slots in sequence.
fn edit_positions(slots: &[usize], matches: &[Option<usize>]) -> Vec<usize> {
    let mut positions = Vec::with_capacity(matches.len());
    let mut next = 0;
    let last = slots.len() - 1;
    for (line, &matched) in matches.iter().enumerate() {
        let Some(index) = matched else { continue };
        if index < next {
            return (0..matches.len()).map(|i| slots[i.min(last)]).collect();
        }
        while positions.len() < line {
            positions.push(slots[next.min(index)]);
            next += 1;
        }
        positions.push(slots[index]);
        next = index + 1;
    }
    while positions.len() < matches.len() {
        positions.push(slots[next.min(last)]);
        next += 1;
    }
    positions
}

fn replace_group(
    rules: &mut Vec<RoutingRule>,
    old_group: &str,
    mut incoming: Vec<RoutingRule>,
    include: impl Fn(&RoutingRule) -> bool,
    restore: impl Fn(&mut RoutingRule, Option<&RoutingRule>),
) -> Result<usize, String> {
    let slots: Vec<_> = rules
        .iter()
        .enumerate()
        .filter(|(_, r)| same_rule_group(&r.group, old_group) && include(r))
        .map(|(i, _)| i)
        .collect();
    let matches = match_editor_rows(rules, &slots, &incoming);
    for (row, &matched) in incoming.iter_mut().zip(&matches) {
        restore(row, matched.map(|i| &rules[slots[i]]));
    }
    let keep = super::rules_batch::deduplicate_group(&mut incoming);
    let Some(first) = keep.iter().position(|&k| k) else {
        return Err("分组里至少要有一条规则".into());
    };
    let new_name = incoming[first].group.trim();
    if !same_rule_group(new_name, old_group)
        && rules
            .iter()
            .any(|r| include(r) && same_rule_group(&r.group, new_name))
    {
        return Err(format!("分组「{new_name}」已存在"));
    }
    let start = slots.first().copied().unwrap_or(rules.len());
    let end = slots.last().map_or(start, |i| i + 1);
    let mut flags = keep.iter();
    incoming.retain(|_| *flags.next().unwrap());
    let n = incoming.len();
    if end - start == slots.len() {
        rules.splice(start..end, incoming);
    } else {
        let matches: Vec<_> = matches
            .into_iter()
            .zip(keep)
            .filter_map(|(original, keep)| keep.then_some(original))
            .collect();
        let mut rows = edit_positions(&slots, &matches)
            .into_iter()
            .zip(incoming)
            .peekable();
        let mut merged = Vec::with_capacity(end - start - slots.len() + n);
        let mut slots = slots.into_iter().peekable();
        for (offset, old) in rules.drain(start..end).enumerate() {
            let pos = start + offset;
            if slots.next_if_eq(&pos).is_some() {
                while let Some((_, row)) = rows.next_if(|(i, _)| *i == pos) {
                    merged.push(row);
                }
            } else {
                merged.push(old);
            }
        }
        rules.splice(start..start, merged);
    }
    Ok(n)
}

/// Distinct non-empty group names in first-seen order (for pickers).
pub fn existing_rule_groups(rules: &[RoutingRule]) -> Vec<String> {
    let mut out = Vec::new();
    for r in rules {
        let g = r.group.trim();
        if g.is_empty() {
            continue;
        }
        if !out.iter().any(|x| x == g) {
            out.push(g.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(group: &str, pattern: &str) -> RoutingRule {
        RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: group.into(),
            rule_type: "domain-suffix".into(),
            pattern: pattern.into(),
            target: "proxy".into(),
            enabled: true,
            priority: 0,
        }
    }

    #[test]
    fn groups_preserve_order_ungrouped_last() {
        let rules = vec![
            r("A", "a.com"),
            r("", "x.com"),
            r("B", "b.com"),
            r("A", "a2.com"),
        ];
        let g = group_rules_for_display(&rules);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0].name, "A");
        assert_eq!(g[0].indices, vec![0, 3]);
        assert_eq!(g[1].name, "B");
        assert_eq!(g[1].indices, vec![2]);
        assert!(g[2].name.is_empty());
        assert_eq!(g[2].indices, vec![1]);
    }

    #[test]
    fn replace_group_keeps_position_and_rejects_name_clash() {
        let mut rules = vec![r("A", "a.com"), r("B", "b.com"), r("A", "a2.com")];
        let snap = snapshot_rule_group(&rules, "A").unwrap();
        assert_eq!(snap.patterns, vec!["a.com", "a2.com"]);
        assert!(!snap.mixed_type);

        let incoming = vec![r("A", "new.com")];
        assert_eq!(replace_rule_group(&mut rules, "A", incoming).unwrap(), 1);
        assert_eq!(rules[0].pattern, "new.com");
        assert_eq!(rules[1].group, "B");

        let clash = vec![r("B", "nope.com")];
        assert!(replace_rule_group(&mut rules, "A", clash).is_err());
        assert_eq!(rules.len(), 2);
    }

    #[test]
    fn whole_group_deduplicates_after_selection_without_touching_other_groups() {
        let mut rules = vec![r("B", "a.com"), r("A", "old.com")];
        let incoming = crate::parse_batch_rules_in_group(
            "DOMAIN-SUFFIX,a.com,DIRECT\nDOMAIN-SET,+.a.com|b.com|b.com,PROXY\n\
             DOMAIN-SUFFIX,a.com,REJECT\nSOURCE,192.0.2.1,DOMAIN-SUFFIX,a.com,PROXY",
            "proxy",
            "A",
        )
        .rules;
        assert_eq!(replace_rule_group(&mut rules, "A", incoming).unwrap(), 3);
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].group, "B");
        assert_eq!(rules[0].target, "proxy");
        assert_eq!(rules[1].target, "direct");
        assert_eq!(rules[2].pattern, "b.com");
        assert_eq!(rules[3].source, "192.0.2.1/32");
    }

    #[test]
    fn text_edits_restore_hidden_fields_and_honor_explicit_changes() {
        let mut rules = vec![r("A", "old.test"), r("B", "b.test"), r("A", "keep.test")];
        rules[2].enabled = false;
        rules[2].priority = 42;
        rules[2].name = "Original".into();
        rules[2].source = "192.0.2.1".into();
        let parse = |text| crate::parse_batch_rules_in_group(text, "proxy", "A").rules;
        let input = parse("SOURCE,192.0.2.1,DOMAIN-SUFFIX,keep.test,DIRECT");
        save_rule_group_edits(&mut rules, "A", input, |_| true, None, None).unwrap();
        assert_eq!(rules[0].group, "B");
        assert_eq!(rules[1].target, "direct");
        assert_eq!(rules[1].name, "Original");
        assert!(!rules[1].enabled);
        assert_eq!(rules[1].priority, 42);

        let input = parse("SOURCE,192.0.2.1,DOMAIN-SUFFIX,keep.test,PROXY # Edited");
        save_rule_group_edits(&mut rules, "A", input, |_| true, Some(true), Some(8)).unwrap();
        assert!(rules[1].enabled);
        assert_eq!(rules[1].priority, 8);
        assert_eq!(rules[1].name, "Edited");
    }

    #[test]
    fn text_edits_keep_remote_ownership_only_for_unchanged_matches_and_exits() {
        let mut rules = vec![r("A", "kept.test"), r("A", "edited.test")];
        for rule in &mut rules {
            rule.remote_id = Some(7);
        }
        let mut input = vec![
            r("B", "kept.test"),
            r("B", "edited.test"),
            r("B", "new.test"),
        ];
        input[1].target = "direct".into();
        save_rule_group_edits(&mut rules, "A", input, |_| true, None, None).unwrap();
        assert_eq!(rules[0].remote_id, Some(7));
        assert_eq!(rules[1].remote_id, None);
        assert_eq!(rules[2].remote_id, None);
    }

    #[test]
    fn legacy_spellings_keep_disabled_rows_after_a_text_round_trip() {
        let mut rules = vec![r("A", "enabled.test")];
        for (kind, pattern) in [
            ("domain-set", "X.test|+.Y.test."),
            ("port", "443"),
            ("geoip", "cn"),
        ] {
            let mut row = r("A", pattern);
            row.rule_type = kind.into();
            row.enabled = false;
            rules.push(row);
        }
        let text = rules
            .iter()
            .map(crate::format_rule_clash_line)
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = crate::parse_batch_rules_in_group(&text, "proxy", "A");
        assert!(parsed.errors.is_empty());
        save_rule_group_edits(&mut rules, "A", parsed.rules, |_| true, None, None).unwrap();
        assert_eq!(rules.len(), 4);
        assert!(rules[0].enabled);
        assert!(rules[1..].iter().all(|r| !r.enabled));
    }

    #[test]
    fn removed_duplicates_and_shortened_sets_keep_the_surviving_slots() {
        let mut rules = vec![
            r("A", "x.test"),
            r("B", "y.test"),
            r("A", "+.x.test|y.test"),
            r("A", "z.test"),
        ];
        rules[0].enabled = false;
        rules[2].rule_type = "domain-set".into();
        rules[2].target = "direct".into();
        let input = crate::parse_batch_rules_in_group(
            "DOMAIN-SUFFIX,x.test,PROXY\nDOMAIN-SET,+.x.test|y.test,DIRECT\nDOMAIN-SUFFIX,z.test,PROXY",
            "proxy", "A",
        ).rules;
        save_rule_group_edits(&mut rules, "A", input, |_| true, None, None).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].group, "B");
        assert_eq!(rules[1].pattern, "+.x.test|y.test");

        rules.insert(0, r("A", "x.test"));
        let input = rules.iter().filter(|r| r.group == "A").cloned().collect();
        replace_rule_group(&mut rules, "A", input).unwrap();
        assert_eq!(rules[1].group, "B");
        assert_eq!(rules[2].pattern, "y.test");
    }

    #[test]
    fn inserted_and_reordered_rows_stay_in_editor_order_around_excluded_rows() {
        let mut rules = vec![r("A", "a"), r("A", "skip"), r("A", "b"), r("B", "last")];
        let edit = |rules: &mut Vec<RoutingRule>, patterns: &[&str]| {
            let input = patterns.iter().map(|p| r("A", p)).collect();
            replace_rule_group_where(rules, "A", input, |r| r.pattern != "skip").unwrap();
            rules
                .iter()
                .map(|r| r.pattern.as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(
            edit(&mut rules, &["a", "new", "b", "c"]),
            "a,skip,new,b,c,last"
        );
        assert_eq!(edit(&mut rules, &["b", "a"]), "b,skip,a,last");
    }

    #[test]
    fn group_outlet_keeps_direct_rules_and_rewrites_an_all_direct_group() {
        let id = "ab".repeat(32);
        let outlet = format!("node:{id}");
        let mut rules = vec![r("Video", "a.com"), r("Video", "ads.com")];
        rules[0].target = "proxy".into();
        rules[1].target = "reject".into();
        assert_eq!(
            group_outlet(&rules, "Video"),
            GroupOutlet::Shared("proxy".into())
        );
        assert_eq!(
            assign_group_outlet(&mut rules, "Video", &outlet).unwrap(),
            1
        );
        assert_eq!(rules[0].target, outlet);
        assert_eq!(rules[1].target, "reject");
        assert_eq!(
            assign_group_outlet(&mut rules, "Video", &outlet).unwrap(),
            0
        );

        let mut direct = vec![r("Home", "baidu.com")];
        direct[0].target = "direct".into();
        assert_eq!(group_outlet(&direct, "Home"), GroupOutlet::Unset);
        assert_eq!(
            assign_group_outlet(&mut direct, "Home", "proxy").unwrap(),
            1
        );
        assert_eq!(direct[0].target, "proxy");
        assert!(assign_group_outlet(&mut direct, "Home", "node:nope").is_err());
    }
}
