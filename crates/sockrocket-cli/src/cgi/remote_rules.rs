//! Merlin remote lists. The daemon always routes from the local, last-good copy.
use super::*;
use sockrocket_core::RoutingRule;
use sockrocket_core::config::{
    model::{RemoteRuleList, remote_rules_from_yaml},
    rule_list::{RuleListPreview, fetch_rule_list, validate_rule_list_url},
    rules_batch::refresh_remote_list,
};

const STALE: &str = "规则或链接已变化，请刷新后重试。";
const INVALID: &str = "远程规则配置无效，请检查高级配置。";

fn lists(map: &Mapping) -> Result<Vec<RemoteRuleList>, J> {
    let lists = remote_rules_from_yaml(map).map_err(|_| err_msg(INVALID))?;
    for (i, entry) in lists.iter().enumerate() {
        if entry.group.trim().is_empty()
            || entry.group.trim() != entry.group
            || lists[..i].iter().any(|other| {
                other.id == entry.id || (other.group == entry.group && other.url == entry.url)
            })
        {
            return Err(err_msg(INVALID));
        }
    }
    Ok(lists)
}

pub(super) fn catalog(map: &Mapping, rules: &[RoutingRule]) -> Result<J, J> {
    let mut rows = Vec::new();
    for list in lists(map)? {
        let count = rules
            .iter()
            .filter(|r| r.remote_id == Some(list.id))
            .count();
        rows.push(json!({
            "id": list.id.to_string(), "url": list.url, "group": list.group,
            "target": list.target, "priority": list.priority,
            "auto_update": list.auto_update, "count": count,
        }));
    }
    Ok(J::Array(rows))
}

pub(super) fn add(
    map: &mut Mapping,
    url: &str,
    target: &str,
    group: &str,
    priority: i32,
    auto_update: bool,
) -> Result<u32, J> {
    validate_rule_list_url(url).map_err(|_| err_msg("规则链接无效"))?;
    let current = lists(map)?;
    if current.iter().any(|r| r.group == group && r.url == url) {
        return Err(err_msg("本组已保存该链接，请选择立即更新，或先解除关联。"));
    }
    let mut id = rand::random::<u32>();
    while current.iter().any(|r| r.id == id) {
        id = rand::random();
    }
    let entry = RemoteRuleList {
        id,
        url: url.into(),
        group: group.into(),
        target: target.into(),
        priority,
        auto_update,
    };
    let value = serde_yaml::to_value(entry).map_err(|_| err_msg(INVALID))?;
    map.entry(ykey("remote_rules"))
        .or_insert_with(|| Y::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| err_msg(INVALID))?
        .push(value);
    Ok(id)
}

fn group_entries<'a>(map: &'a mut Mapping, group: &'a str) -> impl Iterator<Item = &'a mut Y> {
    map.get_mut("remote_rules")
        .and_then(Y::as_sequence_mut)
        .into_iter()
        .flatten()
        .filter(move |list| list["group"].as_str() == Some(group.trim()))
}

pub(super) fn edit_group(map: &mut Mapping, old: &str, new: &str, priority: Option<i32>) {
    for list in group_entries(map, old) {
        list["group"] = Y::String(new.to_owned());
        if let Some(priority) = priority {
            list["priority"] = Y::Number(priority.into());
        }
    }
}

pub(super) fn set_group_target(map: &mut Mapping, group: &str, target: &str, all: bool) {
    for list in group_entries(map, group) {
        if all
            || list["target"]
                .as_str()
                .is_some_and(sockrocket_core::config::group::is_proxy_target)
        {
            list["target"] = Y::String(target.to_owned());
        }
    }
}

fn requested_id(post: &J) -> Option<u32> {
    post["id"].as_str()?.parse().ok()
}

// dispatch holds the mutation lock. Unlinking only removes ownership.
pub(super) fn configure(post: &J, unlink: bool) -> J {
    let Ok(mut map) = load_conf() else {
        return err_msg(INVALID);
    };
    let Some(id) = requested_id(post) else {
        return err_msg("请选择已保存的规则链接。");
    };
    if !proxy_groups::check_revision(&map, post) {
        return err_msg(STALE);
    }
    let Some(entries) = map.get_mut("remote_rules").and_then(Y::as_sequence_mut) else {
        return err_msg(STALE);
    };
    let Some(index) = entries
        .iter()
        .position(|r| r["id"].as_u64() == Some(id.into()))
    else {
        return err_msg(STALE);
    };
    let message = if unlink {
        entries.remove(index);
        if entries.is_empty() {
            map.remove("remote_rules");
        }
        if let Some(rules) = map.get_mut("rules").and_then(Y::as_sequence_mut) {
            for rule in rules {
                if rule["remote_id"].as_u64() == Some(id.into())
                    && let Some(row) = rule.as_mapping_mut()
                {
                    row.remove("remote_id");
                }
            }
        }
        "已解除关联，现有规则已保留。"
    } else {
        let Some(auto) = post["auto_update"].as_bool() else {
            return err_msg("请选择更新方式。");
        };
        entries[index]["auto_update"] = Y::Bool(auto);
        if auto {
            "已开启每日更新。"
        } else {
            "已改为手动更新。"
        }
    };
    match save_conf(&map) {
        Ok(()) => ok_msg(message),
        Err(error) => save_failed(&error),
    }
}

// Inserts and refreshes preserve every other row's relative order. Reuse
// the original YAML for those rows, including firmware-specific fields.
pub(super) fn store_updates(
    map: &mut Mapping,
    rules: Vec<RoutingRule>,
    updated: &[u32],
) -> Result<(), J> {
    let mut old = match map.remove("rules") {
        Some(Y::Sequence(rows)) => rows,
        None | Some(Y::Null) => Vec::new(),
        _ => return Err(err_msg(INVALID)),
    }
    .into_iter()
    .filter(|row| {
        !row["remote_id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .is_some_and(|id| updated.contains(&id))
    });
    let mut rows = Vec::with_capacity(rules.len());
    for rule in rules {
        if rule.remote_id.is_some_and(|id| updated.contains(&id)) {
            rows.push(routing_rule_to_yaml(rule));
        } else {
            rows.push(old.next().ok_or_else(|| err_msg(INVALID))?);
        }
    }
    if old.next().is_some() {
        return Err(err_msg(INVALID));
    }
    map.insert(ykey("rules"), Y::Sequence(rows));
    Ok(())
}

pub(super) fn update(post: &J) -> J {
    let socks = is_running().then(local_socks_addr).flatten();
    let mut runtime = None;
    refresh(post, &mut |list| {
        if runtime.is_none() {
            runtime = Some(CgiRuntime::new()?);
        }
        runtime.as_ref().unwrap().block_on(fetch_rule_list(
            &list.url,
            &list.target,
            &list.group,
            socks,
        ))
    })
    .unwrap_or_else(|e| e)
}

#[derive(Default)]
struct Omissions {
    kinds: std::collections::BTreeMap<&'static str, usize>,
    retained: usize,
}

impl Omissions {
    fn report(&self, mut response: J) -> J {
        if self.kinds.is_empty() {
            return response;
        }
        // Only parser-defined rule types and counts belong in diagnostics.
        let total = self.kinds.values().sum::<usize>();
        let details = self
            .kinds
            .iter()
            .map(|(kind, n)| format!("{kind} × {n}"))
            .collect::<Vec<_>>()
            .join("、");
        let mut message = response["msg"].as_str().unwrap_or_default().to_owned();
        message.push_str(&format!("已跳过 {total} 条暂不支持的规则（{details}）。"));
        if self.retained != 0 {
            message.push_str(&format!(
                "{} 个链接跳过部分规则后有效成员会减少，已保留上次版本，请核对规则格式。",
                self.retained
            ));
        }
        response["msg"] = J::String(message);
        response["skipped"] = json!(self.kinds);
        response["retained_lists"] = json!(self.retained);
        response
    }
}

struct Download<'a> {
    list: &'a RemoteRuleList,
    incoming: Vec<RoutingRule>,
    minimum: usize,
}

fn member_count(rows: &[RoutingRule], owner: Option<u32>) -> usize {
    rows.iter()
        .filter(|r| owner.is_none() || r.remote_id == owner)
        .map(|r| {
            if r.rule_type == "domain-set" {
                r.pattern.split('|').count()
            } else {
                1
            }
        })
        .sum()
}

// A partial file may look large enough until duplicates and local overrides
// have been removed. Check only the affected group, using the actual merger.
// Ordinary updates (including complete MRS lists) need no trial or copy.
fn shrinking_source(
    rules: &[RoutingRule],
    ready: &[Download<'_>],
    ids: &[u32],
) -> Result<Option<usize>, J> {
    let Some(last) = ready.iter().rposition(|d| d.minimum > 0) else {
        return Ok(None);
    };
    let mut trial: Vec<_> = rules
        .iter()
        .filter(|r| r.is_global_destination() && same_rule_group(&r.group, &ready[last].list.group))
        .cloned()
        .collect();
    for (index, d) in ready[..=last].iter().enumerate() {
        refresh_remote_list(&mut trial, d.list, d.incoming.clone(), &ids[index + 1..])
            .map_err(err_msg)?;
        if d.minimum > 0 && member_count(&trial, Some(d.list.id)) < d.minimum {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

// Download outside the config lock. Resolve overlaps within each group before
// moving to the next one, then commit successful updates in a single write.
pub(super) fn refresh(
    post: &J,
    fetch: &mut dyn FnMut(&RemoteRuleList) -> Result<RuleListPreview>,
) -> Result<J, J> {
    let map = load_conf().map_err(|_| err_msg(INVALID))?;
    let mut selected = lists(&map)?;
    let scheduled = post.is_null() || post.as_object().is_some_and(|obj| obj.is_empty());
    if scheduled {
        selected.retain(|entry| entry.auto_update);
        if selected.is_empty() {
            return Ok(ok_msg("没有开启每日更新的规则链接。"));
        }
    } else {
        selected.retain(|entry| Some(entry.id) == requested_id(post));
        if selected.is_empty() {
            return Err(err_msg(STALE));
        }
    }
    let mut rules = load_routing_rules(&map);
    if rules.len() != conf_seq(&map, "rules").len() {
        return Err(err_msg(INVALID));
    }
    let revision = route_trace::revision_for_rules(&map, &rules);
    if !scheduled && post["revision"].as_str() != Some(&revision) {
        return Err(err_msg(STALE));
    }
    let groups = sockrocket_core::config::model::proxy_groups_from_yaml(&map)
        .map_err(|_| err_msg(INVALID))?;
    drop(map);

    let mut updated = Vec::new();
    let mut failures = 0;
    let mut omissions = Omissions::default();
    selected.sort_by(|a, b| a.group.cmp(&b.group));
    for group in selected.chunk_by(|a, b| a.group == b.group) {
        if !rules
            .iter()
            .any(|r| r.is_global_destination() && same_rule_group(&r.group, &group[0].group))
        {
            failures += group.len();
            continue;
        }
        // Resolve duplicate ownership in saved link order. Failed, paused and
        // unselected links keep their old rows, even on a partial refresh.
        let mut ready = Vec::new();
        let offset = updated.len();
        for entry in group {
            if !proxy_groups::valid_target(&entry.target) {
                failures += 1;
                continue;
            }
            let Ok(preview) = fetch(entry) else {
                failures += 1;
                continue;
            };
            let minimum = if preview.skipped.is_empty() {
                0
            } else {
                for (kind, n) in preview.skipped {
                    *omissions.kinds.entry(kind).or_default() += n;
                }
                member_count(&rules, Some(entry.id))
            };
            if let Ok(incoming) = parse_pasted_rules(&preview.text, "", &entry.target, &entry.group)
                && !incoming.is_empty()
                && incoming.iter().all(|r| r.is_global_destination())
                && sockrocket_core::config::group::validate_targets(&groups, &incoming).is_ok()
            {
                if minimum > 0 && member_count(&incoming, None) < minimum {
                    omissions.retained += 1;
                    failures += 1;
                    continue;
                }
                ready.push(Download {
                    list: entry,
                    incoming,
                    minimum,
                });
                updated.push(entry.id);
            } else {
                failures += 1;
            }
        }
        // Once a list is retained its old matches must also win against
        // earlier downloads that expected those matches to become available.
        while let Some(index) = shrinking_source(&rules, &ready, &updated[offset..])? {
            ready.remove(index);
            updated.remove(offset + index);
            omissions.retained += 1;
            failures += 1;
        }
        for (index, d) in ready.into_iter().enumerate() {
            refresh_remote_list(
                &mut rules,
                d.list,
                d.incoming,
                &updated[offset + index + 1..],
            )
            .map_err(err_msg)?;
        }
    }
    if failures == selected.len() {
        return Err(omissions.report(err_msg(
            "远程规则更新失败，已保留原规则，请检查链接和规则内容。",
        )));
    }
    let _guard = storage::MutationGuard::acquire().map_err(|e| save_failed(&e))?;
    let mut map = load_conf().map_err(|_| err_msg(INVALID))?;
    let current = load_routing_rules(&map);
    if revision != route_trace::revision_for_rules(&map, &current) {
        return Err(err_msg(STALE));
    }
    let mut response = if current == rules {
        ok_msg("远程规则已是最新。")
    } else {
        drop(current);
        let previous_sources = accelerated_rule_sources(&map);
        store_updates(&mut map, rules, &updated)?;
        save_hot_rules(&map, previous_sources)
    };
    if failures != 0 && response["ok"] == true {
        response["ok"] = json!(false);
        response["msg"] = json!(format!(
            "已更新 {} 个链接，{failures} 个链接更新失败并保留原规则。",
            selected.len() - failures
        ));
    }
    Ok(omissions.report(response))
}

#[cfg(test)]
mod tests;
