//! The desktop editor and proxy use global rules. Preserve router-specific rows
//! at their original positions when saving a shared configuration.
use sockrocket_core::config::rules_batch::rule_conflict_checker;
use sockrocket_core::{RoutingRule, same_rule_group};

fn global_final(rule: &RoutingRule) -> bool {
    rule.source.is_empty() && !rule.is_global_destination()
}

/// A single-row edit may keep its own match. The desktop fallback is global.
pub fn conflicting_rule<'a>(
    rules: &'a [RoutingRule],
    incoming: &RoutingRule,
    edited: Option<usize>,
) -> Option<&'a RoutingRule> {
    let is_final = global_final(incoming);
    let conflicts = rule_conflict_checker(incoming);
    rules.iter().enumerate().find_map(|(index, rule)| {
        if Some(index) == edited {
            return None;
        }
        let conflict = if is_final {
            global_final(rule)
        } else {
            conflicts(rule)
        };
        conflict.then_some(rule)
    })
}

/// Batch merges resolve repeated FINAL rows within a group, but two groups
/// cannot each supply the desktop fallback.
pub fn conflicting_final_groups(rules: &[RoutingRule], incoming: &[RoutingRule]) -> bool {
    let Some(first) = incoming.iter().find(|rule| global_final(rule)) else {
        return false;
    };
    rules
        .iter()
        .chain(incoming)
        .any(|rule| global_final(rule) && !same_rule_group(&rule.group, &first.group))
}

pub fn split(rules: Vec<RoutingRule>) -> (Vec<RoutingRule>, Vec<(usize, RoutingRule)>) {
    let mut global = Vec::new();
    let mut scoped = Vec::new();
    for (index, rule) in rules.into_iter().enumerate() {
        if rule.source.is_empty() {
            global.push(rule);
        } else {
            scoped.push((index, rule));
        }
    }
    (global, scoped)
}

pub fn for_storage(global: &[RoutingRule], scoped: &[(usize, RoutingRule)]) -> Vec<RoutingRule> {
    let mut result = Vec::with_capacity(global.len() + scoped.len());
    let mut remaining = global.iter();
    for (index, rule) in scoped {
        result.extend(
            remaining
                .by_ref()
                .take(index.saturating_sub(result.len()))
                .cloned(),
        );
        result.push(rule.clone());
    }
    result.extend(remaining.cloned());
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use sockrocket_core::{make_typed_rule, parse_batch_rules_in_group};

    #[test]
    fn edits_ignore_self_and_other_groups_but_check_packed_members() {
        let rules = vec![
            make_typed_rule("domain", "a.invalid", "direct", "Media").unwrap(),
            make_typed_rule("domain-set", "a.invalid|+.b.invalid", "proxy", "Work").unwrap(),
        ];
        let mut edit = rules[0].clone();
        edit.target = "reject".into();
        assert!(conflicting_rule(&rules, &edit, Some(0)).is_none());
        assert!(conflicting_rule(&rules, &edit, None).is_some());
        edit.group = "Work".into();
        assert!(conflicting_rule(&rules, &edit, Some(0)).is_some());
        edit.group = "Personal".into();
        assert!(conflicting_rule(&rules, &edit, None).is_none());
    }

    #[test]
    fn desktop_final_remains_unique_across_groups() {
        let a = make_typed_rule("final", "*", "proxy", "A").unwrap();
        let b = make_typed_rule("match", "*", "direct", "B").unwrap();
        let rules = [a];
        assert!(conflicting_rule(&rules, &b, None).is_some());
        assert!(conflicting_rule(&rules, &b, Some(0)).is_none());
        assert!(!conflicting_final_groups(&rules, &rules));
        assert!(conflicting_final_groups(&rules, std::slice::from_ref(&b)));
        assert!(conflicting_final_groups(&[], &[rules[0].clone(), b]));
    }

    #[test]
    fn only_global_rules_are_active_and_router_rows_survive_desktop_edits() {
        let input = "DOMAIN,a.invalid,DIRECT\nSOURCE,192.0.2.5,DOMAIN,b.invalid,REJECT\nDOMAIN,c.invalid,PROXY\nSOURCE,192.0.2.6,DOMAIN,d.invalid,DIRECT";
        let parsed = parse_batch_rules_in_group(input, "proxy", "Media");
        assert!(parsed.errors.is_empty());
        let original = serde_yaml::to_string(&parsed.rules).unwrap();
        let (mut global, scoped) = split(parsed.rules);
        assert_eq!(global.len(), 2);
        assert!(global.iter().all(|r| r.source.is_empty()));
        assert_eq!(
            serde_yaml::to_string(&for_storage(&global, &scoped)).unwrap(),
            original
        );
        global.clear();
        let saved = for_storage(&global, &scoped);
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].pattern, "b.invalid");
        assert_eq!(saved[1].pattern, "d.invalid");
    }
}
