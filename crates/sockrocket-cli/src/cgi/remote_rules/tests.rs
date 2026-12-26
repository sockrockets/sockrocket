use super::super::tests::{SAMPLE, TestEnv};
use super::*;
use sockrocket_core::config::rule_list::{preview_rule_list, preview_rule_list_bytes};

const URL: &str = "https://example.invalid/list?token=private";

fn import(url: &str, text: &str, auto: bool) -> J {
    let preview = preview_rule_list(text, "proxy", "Work").unwrap();
    let token = rule_preview_cache::store_remote(&preview.text, url, "proxy", "Work").unwrap();
    let body = json!({
        "group":"Work", "group_only":true, "target":"proxy", "priority":7,
        "preview_token":token, "remote_url":url, "auto_update":auto
    });
    let result = dispatch("batch_add_rules", &body);
    assert_eq!(result["ok"], true, "{result}");
    fs::remove_dir_all(rule_preview_cache::root()).unwrap();
    let read = act_get_rules();
    read["remote_rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["url"] == url)
        .unwrap()
        .clone()
}

fn request(link: &J) -> J {
    json!({"id":link["id"], "revision":act_get_rules()["revision"]})
}

fn sync(post: J, text: &str) -> J {
    refresh(&post, &mut |entry| {
        preview_rule_list(text, &entry.target, &entry.group)
    })
    .unwrap_or_else(|error| error)
}

fn saved() -> Vec<RoutingRule> {
    load_routing_rules(&load_conf().unwrap())
}

#[test]
fn binds_preview_to_url_group_and_exit_and_rejects_duplicate_link() {
    let _env = TestEnv::new(SAMPLE);
    let before = fs::read(conf_path()).unwrap();
    assert_eq!(act_get_rules()["remote_rules"], json!([]));
    let text = "DOMAIN,one.test,PROXY";
    let token = rule_preview_cache::store_remote(text, URL, "proxy", "Work").unwrap();
    let cache = fs::read_to_string(rule_preview_cache::root().join(&token)).unwrap();
    assert!(!cache.contains("private"));
    assert_eq!(rule_preview_cache::load(&token).unwrap(), text);
    let body = json!({"group_only":true,"group":"Work","target":"proxy",
        "remote_url":URL,"preview_token":token,"auto_update":true});
    for (key, bad) in [
        ("group", "Other"),
        ("remote_url", "https://other.invalid"),
        ("target", "direct"),
    ] {
        let mut changed = body.clone();
        changed[key] = json!(bad);
        assert_eq!(
            dispatch("batch_add_rules", &changed)["preview_unavailable"],
            true
        );
    }
    assert_eq!(fs::read(conf_path()).unwrap(), before);
    assert_eq!(dispatch("batch_add_rules", &body)["ok"], true);
    let written = fs::read(conf_path()).unwrap();
    assert_eq!(dispatch("batch_add_rules", &body)["ok"], false);
    assert_eq!(fs::read(conf_path()).unwrap(), written);
    assert!(!act_export_rules().to_string().contains("private"));
    fs::remove_dir_all(rule_preview_cache::root()).unwrap();
}

#[test]
fn daily_sync_preserves_manual_other_sources_and_bound_disabled_groups() {
    let _env = TestEnv::new(&SAMPLE.replace("rules: []",
       "explicit_group_bindings: true\ndevice_rule_groups:\n  - {source: '192.0.2.8', group: Work, target: direct}\nrules:\n  - {group: Work, rule_type: domain, pattern: local.test, target: reject}\n  - {group: Other, rule_type: domain, pattern: old.test, target: direct}"));
    let link = import(URL, "DOMAIN,old.test\nDOMAIN,local.test", true);
    let second = import("https://other.invalid/b", "DOMAIN,other.test,DIRECT", false);
    assert_eq!(link["count"], 1);
    let initial = act_get_rules();
    assert_eq!(
        dispatch(
            "set_rule_group_enabled",
            &json!({"group":"Work","enabled":false})
        )["ok"],
        true
    );
    let response = refresh(&J::Null, &mut |list| {
        assert_eq!(list.url, URL);
        preview_rule_list(
            "DOMAIN-SET,local.test|other.test|new.test,PROXY\nDOMAIN,new.test,PROXY",
            &list.target,
            &list.group,
        )
    })
    .unwrap();
    assert_eq!(response["ok"], true, "{response}");
    let now = saved();
    assert_eq!(now.len(), 4);
    assert!(now.iter().filter(|r| r.group == "Work").all(|r| !r.enabled));
    assert!(
        now.iter()
            .any(|r| r.group == "Other" && r.pattern == "old.test" && r.enabled)
    );
    assert!(
        now.iter().any(|r| r.pattern == "new.test"
            && r.priority == 7
            && r.remote_id == requested_id(&link))
    );
    assert!(
        now.iter()
            .any(|r| r.pattern == "local.test" && r.target == "reject" && r.remote_id.is_none())
    );
    assert!(now.iter().any(|r| r.pattern == "other.test"
        && r.target == "direct"
        && r.remote_id == requested_id(&second)));
    assert_eq!(
        act_get_rules()["device_rule_groups"],
        initial["device_rule_groups"]
    );
    let raw = fs::read(conf_path()).unwrap();
    let backup = fs::read(conf_path().with_extension("yaml.bak")).unwrap();
    assert_eq!(sync(json!({}), "DOMAIN,new.test")["ok"], true);
    assert_eq!(fs::read(conf_path()).unwrap(), raw);
    assert_eq!(
        fs::read(conf_path().with_extension("yaml.bak")).unwrap(),
        backup
    );
    assert_eq!(sync(request(&second), "DOMAIN,fresh.test")["ok"], true);
    assert!(saved().iter().any(|r| r.pattern == "fresh.test"));
}

#[test]
fn duplicates_are_not_claimed_and_edited_rules_survive_unlink_and_refresh() {
    let _env = TestEnv::new(SAMPLE);
    assert_eq!(
        dispatch(
            "batch_add_rules",
            &json!({"group":"Work","text":"DOMAIN,local.test,REJECT"})
        )["ok"],
        true
    );
    let link = import(URL, "DOMAIN,local.test", false);
    assert_eq!(link["count"], 0);
    assert_eq!(sync(request(&link), "DOMAIN,edit.test")["ok"], true);
    let old = saved();
    assert_eq!(old.len(), 2);
    let index = old.iter().position(|r| r.pattern == "edit.test").unwrap();
    let mut edit = rule_edit_snapshot(&old[index]);
    edit["index"] = json!(index);
    edit["expected"] = edit.clone();
    edit["expected"].as_object_mut().unwrap().remove("index");
    edit["target"] = json!("reject");
    assert_eq!(dispatch("update_rule", &edit)["ok"], true);
    assert_eq!(
        sync(request(&link), "DOMAIN,edit.test\nDOMAIN,extra.test")["ok"],
        true
    );
    assert_eq!(saved().len(), 3);
    assert!(
        saved()
            .iter()
            .any(|r| r.pattern == "edit.test" && r.target == "reject" && r.remote_id.is_none())
    );
    let toggle = request(&link);
    let mut enabled = toggle.clone();
    enabled["auto_update"] = json!(true);
    assert_eq!(
        dispatch("set_remote_rule_auto_update", &enabled)["ok"],
        true
    );
    assert_eq!(dispatch("unlink_remote_rule", &toggle)["ok"], false);
    let before = act_get_rules();
    assert_eq!(dispatch("unlink_remote_rule", &request(&link))["ok"], true);
    assert_eq!(act_get_rules()["rules"], before["rules"]);
    assert_eq!(act_get_rules()["remote_rules"], json!([]));
    assert!(saved().iter().all(|r| r.remote_id.is_none()));
    assert_eq!(
        refresh(&J::Null, &mut |_| panic!("unlinked")).unwrap()["ok"],
        true
    );
}

#[test]
fn rejects_failed_and_stale_downloads_without_overwriting_edits() {
    let _env = TestEnv::new(SAMPLE);
    let link = import(URL, "DOMAIN,old.test", true);
    let prior = fs::read(conf_path()).unwrap();
    for invalid in ["", "MATCH,PROXY", "IP-CIDR,bad,REJECT"] {
        assert_eq!(sync(request(&link), invalid)["ok"], false);
        assert_eq!(fs::read(conf_path()).unwrap(), prior);
    }
    let failure = refresh(&J::Null, &mut |_| anyhow::bail!("failed {URL}")).unwrap_err();
    assert!(!failure.to_string().contains("private"));
    let task = request(&link);
    let stale = refresh(&task, &mut |entry| {
        assert_eq!(dispatch("unlink_remote_rule", &task)["ok"], true);
        preview_rule_list("DOMAIN,new.test", &entry.target, &entry.group)
    })
    .unwrap_err();
    assert_eq!(stale["ok"], false);
    assert_eq!(saved()[0].pattern, "old.test");
    assert_eq!(act_get_rules()["remote_rules"], json!([]));
}

#[test]
fn renamed_list_follows_group_and_is_removed_on_group_deletion() {
    let _env = TestEnv::new(SAMPLE);
    let link = import(URL, "DOMAIN,one.test", true);
    let rename =
        json!({"group":"Work","new_group":"AI","text":"DOMAIN,one.test,PROXY","priority":41});
    assert_eq!(dispatch("replace_rule_group", &rename)["ok"], true);
    let remote = &act_get_rules()["remote_rules"][0];
    assert_eq!(remote["group"], "AI");
    assert_eq!(remote["count"], 1);
    assert_eq!(sync(request(&link), "DOMAIN,two.test")["ok"], true);
    assert_eq!(saved()[0].priority, 41);
    assert_eq!(saved()[0].group, "AI");
    let delete = json!({"group":"AI","destinations_only":true,"expected_revision": act_get_rules()["revision"]});
    assert_eq!(dispatch("delete_rule_group", &delete)["ok"], true);
    assert_eq!(act_get_rules()["remote_rules"], json!([]));
    assert!(saved().is_empty());
}

#[test]
fn mixed_lists_report_skips_and_only_block_effective_shrinkage() {
    let _env = TestEnv::new(SAMPLE);
    let link = import(URL, "DOMAIN,old.test", false);
    let mixed =
        "DOMAIN,old.test\nDOMAIN,new.test\nIP-ASN,64496\nIP-ASN,64497\nPROCESS-NAME,private";
    // Both the first update and an unchanged retry should explain omissions.
    for _ in 0..2 {
        let result = sync(request(&link), mixed);
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["skipped"], json!({"IP-ASN":2,"PROCESS-NAME":1}));
        assert_eq!(result["retained_lists"], 0);
        let message = result["msg"].as_str().unwrap();
        assert!(message.contains("跳过 3 条") && message.contains("IP-ASN × 2"));
        assert!(!result.to_string().contains("private"));
        assert_eq!(saved().len(), 2);
    }
    let before = fs::read(conf_path()).unwrap();
    let rejected = sync(request(&link), "DOMAIN,new.test\nGEOSITE,cn");
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["skipped"]["GEOSITE"], 1);
    assert_eq!(rejected["retained_lists"], 1);
    assert!(rejected["msg"].as_str().unwrap().contains("保留上次版本"));
    assert_eq!(fs::read(conf_path()).unwrap(), before);
    let complete = sync(request(&link), "DOMAIN,new.test");
    assert_eq!(complete["ok"], true);
    assert!(complete.get("skipped").is_none());
    assert_eq!(saved().len(), 1);
}

#[test]
fn scheduled_partial_refresh_respects_ownership_after_group_deduplication() {
    let _env = TestEnv::new(SAMPLE);
    let first = import(URL, "DOMAIN-SET,a.test|aa.test,PROXY", true);
    let second = import(
        "https://example.invalid/b",
        "DOMAIN,b.test\nDOMAIN,bb.test",
        true,
    );
    let third = import("https://example.invalid/c", "DOMAIN,c.test", true);
    let original = saved();
    let result = refresh(&J::Null, &mut |list| {
        let text = if Some(list.id) == requested_id(&first) {
            // This would have two members if the second list gave up b.test.
            "DOMAIN,a.test\nDOMAIN,b.test\nIP-ASN,64496"
        } else if Some(list.id) == requested_id(&second) {
            // Two rows, just one actual match.
            "DOMAIN,bb.test\nDOMAIN-SET,bb.test,PROXY\nIP-ASN,64497"
        } else {
            "DOMAIN-SET,aa.test|fresh.test,PROXY\nPROCESS-NAME,private"
        };
        preview_rule_list(text, &list.target, &list.group)
    })
    .unwrap();
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["saved"], true);
    assert_eq!(result["retained_lists"], 2);
    assert_eq!(result["skipped"], json!({"IP-ASN":2,"PROCESS-NAME":1}));
    assert!(!result.to_string().contains("private"));
    let current = saved();
    for old in original
        .iter()
        .filter(|r| r.remote_id != requested_id(&third))
    {
        assert!(current.contains(old), "{old:?}");
    }
    let mut updated = current
        .iter()
        .filter(|r| r.remote_id == requested_id(&third));
    assert_eq!(updated.next().unwrap().pattern, "fresh.test");
    assert!(updated.next().is_none());
}

#[test]
fn refreshes_large_mrs_and_then_replaces_it_with_clash() {
    let _env = TestEnv::new(SAMPLE);
    let link = import(URL, "DOMAIN,old.test", true);
    let data = include_bytes!("../../../../sockrocket-core/tests/fixtures/mrs/cn.mrs");
    let result = refresh(&J::Null, &mut |list| {
        preview_rule_list_bytes(data, &list.target, &list.group)
    })
    .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        saved()
            .iter()
            .map(|r| r.pattern.split('|').count())
            .sum::<usize>(),
        110_177
    );
    let before = fs::read(conf_path()).unwrap();
    // More rows than the packed MRS, but far fewer effective members.
    let mut partial = String::from("IP-ASN,64496");
    for i in 0..=saved().len() {
        partial.push_str(&format!("\nDOMAIN,site{i}.test"));
    }
    let result = sync(J::Null, &partial);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["retained_lists"], 1);
    assert_eq!(fs::read(conf_path()).unwrap(), before);
    assert_eq!(
        sync(request(&link), "payload:\n  - '+.new.test'")["ok"],
        true
    );
    let rules = saved();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].rule_type, "domain-suffix");
    assert_eq!(rules[0].pattern, "new.test");
}

#[test]
fn a_match_can_move_between_sources_in_one_run_and_failed_sources_are_protected() {
    let _env = TestEnv::new(SAMPLE);
    let first = import(URL, "DOMAIN,one.test", true);
    let second = import("https://other.invalid/b", "DOMAIN,two.test,DIRECT", true);
    let swapped = refresh(&J::Null, &mut |list| {
        let text = if list.url == URL {
            "DOMAIN,two.test"
        } else {
            "DOMAIN,one.test,DIRECT"
        };
        preview_rule_list(text, &list.target, &list.group)
    })
    .unwrap();
    assert_eq!(swapped["ok"], true);
    let rules = saved();
    assert_eq!(rules.len(), 2);
    assert!(
        rules
            .iter()
            .any(|r| r.pattern == "two.test" && r.remote_id == requested_id(&first))
    );
    assert!(
        rules
            .iter()
            .any(|r| r.pattern == "one.test" && r.remote_id == requested_id(&second))
    );
    let partial = refresh(&J::Null, &mut |list| {
        if list.url != URL {
            anyhow::bail!("network failure")
        }
        preview_rule_list(
            "DOMAIN-SET,one.test|new.test,PROXY",
            &list.target,
            &list.group,
        )
    })
    .unwrap();
    assert_eq!(partial["ok"], false);
    let rules = saved();
    assert_eq!(rules.len(), 2);
    assert!(
        rules
            .iter()
            .any(|r| r.pattern == "new.test" && r.remote_id == requested_id(&first))
    );
    assert!(rules.iter().any(|r| r.pattern == "one.test"
        && r.target == "direct"
        && r.remote_id == requested_id(&second)));
}

#[test]
fn new_link_respects_disabled_group_and_refresh_preserves_interleaved_yaml() {
    let _env = TestEnv::new(&SAMPLE.replace(
        "rules: []",
        r#"rules:
  - {group: Work, rule_type: domain, pattern: local.test, target: reject, enabled: false, custom: keep}
  - {group: Other, rule_type: domain, pattern: other.test, target: proxy, custom: keep}"#,
    ));
    let link = import(URL, "DOMAIN,a.test\nDOMAIN,b.test", true);
    assert!(
        saved()
            .iter()
            .filter(|row| row.group == "Work")
            .all(|row| !row.enabled)
    );
    let mut config = load_conf().unwrap();
    let rows = config.get_mut("rules").unwrap().as_sequence_mut().unwrap();
    rows.swap(1, 3);
    save_conf(&config).unwrap();
    let original = saved();
    assert_eq!(original[1].group, "Other");
    assert_eq!(
        sync(
            request(&link),
            "DOMAIN,a.test\nDOMAIN,b.test\nDOMAIN,c.test"
        )["ok"],
        true
    );
    let config = load_conf().unwrap();
    let rules = load_routing_rules(&config);
    assert_eq!(rules[1], original[1]);
    assert_eq!(rules[2], original[2]);
    assert_eq!(rules[3], original[3]);
    assert_eq!(rules[4].pattern, "c.test");
    assert!(!rules[4].enabled);
    for i in [1, 2] {
        assert_eq!(
            conf_seq(&config, "rules")[i]["custom"].as_str(),
            Some("keep")
        );
    }
}
