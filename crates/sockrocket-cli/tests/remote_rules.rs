//! Each action starts a separate CGI process, like the Merlin firmware bridge.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("sr-remote-rules-{:032x}", rand::random::<u128>()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("config.yaml"),
            r#"
listen_addr: 127.0.0.1
socks_port: 1080
http_port: 1087
nodes: []
subscriptions: []
explicit_group_bindings: true
device_rule_groups:
  - {source: '192.0.2.5/32', group: Work, target: direct, priority: 12}
rules:
  - {group: Work, rule_type: domain, pattern: local.invalid, target: direct, priority: 9}
  - {group: Other, rule_type: domain, pattern: old.invalid, target: reject}
"#,
        )
        .unwrap();
        Self(root)
    }

    fn call(&self, action: &str, body: Value) -> Value {
        let body = body.to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_sockrocket-cli"))
            .arg("cgi")
            .env("SOCKROCKET_DIR", &self.0)
            .env("TMPDIR", &self.0)
            .env("TMP", &self.0)
            .env("TEMP", &self.0)
            .env("SOCKROCKET_LOCAL_RPC", "1")
            .env_remove("SOCKROCKET_RPC_ENCODING")
            .env("REQUEST_METHOD", "POST")
            .env("QUERY_STRING", format!("action={action}"))
            .env("CONTENT_LENGTH", body.len().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{action} failed");
        let stdout = String::from_utf8(output.stdout).unwrap();
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
    }

    fn success(&self, action: &str, body: Value) -> Value {
        let response = self.call(action, body);
        assert_eq!(response["ok"], true, "{action}: {response}");
        response
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_rules(snapshot: &Value, remote: &str) {
    let rules = snapshot["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 3, "{rules:?}");
    for (group, pattern, target, priority) in [
        ("Work", "local.invalid", "direct", 9),
        ("Other", "old.invalid", "reject", 0),
        ("Work", remote, "proxy", 5),
    ] {
        assert!(
            rules.iter().any(|r| r["group"] == group
                && r["pattern"] == pattern
                && r["target"] == target
                && r["priority"] == priority),
            "{rules:?}"
        );
    }
}

#[test]
fn saved_link_refreshes_only_its_own_rules_and_can_be_paused_or_unlinked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/rules.list?key=test",
        listener.local_addr().unwrap()
    );
    let server = thread::spawn(move || {
        for (status, body) in [
            (
                "200 OK",
                "DOMAIN,old.invalid\nDOMAIN,local.invalid,REJECT\n",
            ),
            ("200 OK", "DOMAIN,new.invalid\nDOMAIN,new.invalid\n"),
            ("206 Partial Content", "DOMAIN,prefix.invalid\n"),
            (
                "200 OK\r\nContent-Range: bytes 0-21/300",
                "DOMAIN,prefix.invalid\n",
            ),
            ("503 Unavailable", ""),
            (
                "200 OK",
                "DOMAIN,manual.invalid\nDOMAIN,local.invalid,REJECT\n",
            ),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut lines = BufReader::new(&socket).lines();
            assert!(
                lines
                    .next()
                    .unwrap()
                    .unwrap()
                    .starts_with("GET /rules.list?key=test ")
            );
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    let fixture = Fixture::new();
    let read = || fixture.success("get_rules", json!({}));
    let initial = read();
    let preview = fixture.success(
        "fetch_rule_list",
        json!({
            "url":url, "target":"proxy", "group":"Work", "cache_preview":true
        }),
    );
    assert!(preview["preview_token"].is_string());
    assert_eq!(read()["revision"], initial["revision"]);
    fixture.success("batch_add_rules", json!({
        "group_only":true, "destinations_only":true, "group":"Work", "target":"proxy",
        "priority":5, "preview_token":preview["preview_token"], "remote_url":url, "auto_update":true
    }));
    let imported = read();
    assert_rules(&imported, "old.invalid");
    let links = imported["remote_rules"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    let id = links[0]["id"].as_str().unwrap();
    assert_eq!(links[0]["url"], url);
    assert_eq!(links[0]["group"], "Work");
    assert_eq!(links[0]["count"], 1);
    assert_eq!(links[0]["auto_update"], true);

    fixture.success("update_remote_rules", json!({}));
    let updated = read();
    assert_rules(&updated, "new.invalid");
    assert_eq!(updated["device_rule_groups"], initial["device_rule_groups"]);

    let path = fixture.0.join("config.yaml");
    let before = fs::read(&path).unwrap();
    for _ in 0..3 {
        let failed = fixture.call(
            "update_remote_rules",
            json!({"id":id, "revision":updated["revision"]}),
        );
        assert_eq!(failed["ok"], false, "{failed}");
        assert_eq!(fs::read(&path).unwrap(), before);
        let after = read();
        assert_eq!(after["device_rule_groups"], initial["device_rule_groups"]);
        assert_eq!(after["rules"], updated["rules"]);
    }
    let retained = read();
    assert_eq!(retained["rules"], updated["rules"]);
    assert_eq!(retained["remote_rules"][0]["id"], id);

    fixture.success(
        "set_remote_rule_auto_update",
        json!({
            "id":id, "revision":retained["revision"], "auto_update":false
        }),
    );
    fixture.success("update_remote_rules", json!({}));
    let paused = read();
    assert_eq!(paused["remote_rules"][0]["auto_update"], false);
    assert_eq!(paused["rules"], updated["rules"]);

    fixture.success(
        "update_remote_rules",
        json!({"id":id, "revision":paused["revision"]}),
    );
    let manual = read();
    assert_rules(&manual, "manual.invalid");
    server.join().unwrap();

    fixture.success(
        "unlink_remote_rule",
        json!({"id":id, "revision":manual["revision"]}),
    );
    let unlinked = read();
    assert_eq!(unlinked["remote_rules"], json!([]));
    assert_eq!(unlinked["rules"], manual["rules"]);
    assert_eq!(
        unlinked["device_rule_groups"],
        initial["device_rule_groups"]
    );
}

#[test]
fn scheduled_cgi_skips_paused_sources_and_never_replaces_rules_on_validation_failure() {
    let fixture = Fixture::new();
    let path = fixture.0.join("config.yaml");
    let yaml = fs::read_to_string(&path).unwrap().replace(
        "group: Work, rule_type:",
        "group: Work, remote_id: 123, rule_type:",
    );
    fs::write(&path,format!("{yaml}remote_rules:\n  - {{id: 123, url: 'file:///invalid', group: Work, target: direct, priority: 9, auto_update: false}}\n")).unwrap();
    let before = fs::read(&path).unwrap();
    let snapshot = fixture.success("get_rules", json!({}));
    let link = &snapshot["remote_rules"][0];
    assert_eq!(link["id"], "123");
    assert_eq!(link["count"], 1);
    fixture.success("update_remote_rules", json!({}));
    let request = json!({"id":link["id"],"revision":snapshot["revision"]});
    let failed = fixture.call("update_remote_rules", request.clone());
    assert_eq!(failed["ok"], false);
    assert_eq!(fs::read(&path).unwrap(), before);
    fixture.success("unlink_remote_rule", request);
    let after = fixture.success("get_rules", json!({}));
    assert_eq!(after["remote_rules"], json!([]));
    assert_eq!(after["rules"], snapshot["rules"]);
    assert_eq!(after["device_rule_groups"], snapshot["device_rule_groups"]);
    let saved = fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("remote_id"));
    assert!(!saved.contains("file:///invalid"));
}
