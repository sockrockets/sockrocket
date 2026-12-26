//! One detached worker owns the complete batch; firmware RPC only starts/polls it.
use super::*;
use sha2::{Digest, Sha256};
use std::process::Stdio;

// The batch and single-probe CGI processes share the router clock. Use the
// request start, so an old slow probe cannot supersede a newer measurement.
pub(super) fn started_at_us() -> u64 {
    let us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    // Outside JavaScript's safe integer range, fall back to tab-local ordering.
    if us < 1 << 53 { us as u64 } else { 0 }
}

fn root() -> PathBuf {
    let scope = format!(
        "{:x}",
        Sha256::digest(sockrocket_dir().to_string_lossy().as_bytes())
    );
    env::temp_dir().join(format!("sockrocket-speedtest-{}", &scope[..16]))
}
fn read(name: &str) -> Result<J> {
    Ok(serde_json::from_slice(&fs::read(root().join(name))?)?)
}
fn write(name: &str, value: &J) -> Result<()> {
    sockrocket_core::config::storage::atomic_write_private(
        &root().join(name),
        &serde_json::to_string(value)?,
        false,
    )
}
pub(super) fn key(index: usize, value: &Y) -> String {
    // Include credentials/transport in the opaque identity, and distinguish duplicates.
    let canonical = serde_json::to_value(value).unwrap_or(J::Null);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    format!("{index}-{:x}", Sha256::digest(&bytes))
}
// Jobs use the bootstrap policy from the same snapshot as their nodes.
// Keep unrelated settings (especially DNS URLs and hosts) out of input.json.
pub(super) fn probe_dns(map: &Mapping) -> J {
    let mut policy = json!({});
    if let Some(dns) = map.get("dns").filter(|value| !value.is_null()) {
        if !dns.is_mapping() {
            return J::Null;
        }
        for key in ["bootstrap_servers", "timeout_secs"] {
            if let Some(value) = dns.get(key) {
                policy[key] = serde_json::to_value(value).unwrap_or(J::Null);
            }
        }
    }
    policy
}

pub(super) fn configure_dns(policy: J, nodes: &[Y]) -> Result<()> {
    let settings = sockrocket_core::config::dns::DnsSettings::from_json(policy)?;
    // node_tcp_latency_test and create_outbound_unwarmed still consult each
    // node's explicit server DNS before using this process-wide fallback.
    sockrocket_core::dns::configure_bootstrap(
        &settings,
        nodes.iter().map(|node| node_display_field(node, "server")),
    )
}

fn running(state: &J) -> bool {
    if state["state"] != "running" {
        return false;
    }
    let pid = state["pid"].as_u64().unwrap_or(0);
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .is_some_and(|args| {
                let fields: Vec<_> = args.split(|b| *b == 0).collect();
                fields.contains(&b"--speedtest-worker".as_slice())
                    && fields.contains(&state["id"].as_str().unwrap_or("").as_bytes())
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    }
}
pub(super) fn status() -> J {
    let _guard = if root().exists() {
        match sockrocket_core::config::storage::MutationGuard::acquire(&root().join("launch")) {
            Ok(guard) => Some(guard),
            Err(_) => return json!({"error_code":"busy","error":"Speed test state busy"}),
        }
    } else {
        None
    };
    let mut state =
        read("state.json").unwrap_or(json!({"state":"idle","results":[],"completed":0,"total":0}));
    if state["state"] == "running" && !running(&state) {
        state["state"] = json!("interrupted");
    }
    json!({"ok":true,"job":state})
}
pub(super) fn start(post: &J) -> J {
    let started = started_at_us();
    let result = (|| -> Result<J> {
        anyhow::ensure!(
            matches!(post["mode"].as_str(), Some("tcp" | "http")),
            "Invalid probe mode"
        );
        anyhow::ensure!(
            post["request_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= 64),
            "Invalid request ID"
        );
        fs::create_dir_all(root())?;
        anyhow::ensure!(
            !fs::symlink_metadata(root())?.file_type().is_symlink(),
            "Invalid job directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root(), fs::Permissions::from_mode(0o700))?;
        }
        let _guard =
            sockrocket_core::config::storage::MutationGuard::acquire(&root().join("launch"))?;
        if let Ok(state) = read("state.json") {
            if running(&state) {
                return Ok(json!({"ok":true,"job":state,"existing":true}));
            }
            // Idempotent start if the launch response was lost and retried.
            if post["request_id"].as_str().is_some() && post["request_id"] == state["request_id"] {
                return Ok(json!({"ok":true,"job":state,"existing":true}));
            }
        }
        let map = load_conf()?;
        let nodes = conf_seq(&map, "nodes");
        let id = format!("{:032x}", rand::random::<u128>());
        write(
            "input.json",
            &json!({"nodes":nodes,"mode":post["mode"],"dns":probe_dns(&map)}),
        )?;
        let mut state = json!({"id":id,"request_id":post["request_id"],"started_at_us":started,
            "state":"running","pid":0,"total":nodes.len(),"completed":0,"results":[]});
        write("state.json", &state)?;
        let mut command = Command::new(env::current_exe()?);
        command
            .args(["--speedtest-worker", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        state["pid"] = json!(child.id());
        write("state.json", &state)?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(json!({"ok":true,"job":state}))
    })();
    result.unwrap_or_else(|_| json!({"ok":false,"msg":"Cannot start speed test job"}))
}
pub fn worker(id: &str) -> Result<()> {
    // The parent publishes the PID before releasing this lock.
    let guard = sockrocket_core::config::storage::MutationGuard::acquire(&root().join("launch"))?;
    let mut state = read("state.json")?;
    anyhow::ensure!(state["id"] == id, "Stale speed test worker");
    let mut input = read("input.json")?;
    let _ = fs::remove_file(root().join("input.json"));
    drop(guard);
    let nodes: Vec<Y> = serde_json::from_value(input["nodes"].take())?;
    configure_dns(input["dns"].take(), &nodes)?;
    let http = input["mode"] == "http";
    let rt = CgiRuntime::new()?;
    rt.block_on(async {
        let protocol_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let mut queue = nodes.into_iter().enumerate();
        let mut tasks = tokio::task::JoinSet::new();
        let mut last_save = std::time::Instant::now();
        loop {
            while tasks.len() < 8 {
                let Some((index, raw)) = queue.next() else {
                    break;
                };
                let slots = protocol_slots.clone();
                tasks.spawn(async move {
                    let key = key(index, &raw);
                    let Ok(node) = sockrocket_core::Node::from_yaml_value(raw) else {
                        return json!({"key":key,"latency":-1,"failure":"invalid node"});
                    };
                    // A quick batch still uses HTTP for UDP-based protocols.
                    let quick = use_tcp_probe(&node, http);
                    let path = if quick { "tcp" } else { "http" };
                    let result: Result<u32> = async {
                        let _permit = if quick {
                            None
                        } else {
                            Some(slots.acquire().await?)
                        };
                        probe_node_latency(&node, quick).await
                    }
                    .await;
                    match result {
                        Ok(ms) => json!({"key":key,"path":path,"latency":ms}),
                        Err(err) => json!({"key":key,"path":path,"latency":-1,"failure":sockrocket_core::classify_probe_error(&err).label()}),
                    }
                });
            }
            let Some(result) = tasks.join_next().await else {
                break;
            };
            state["results"].as_array_mut().unwrap().push(result?);
            state["completed"] = json!(state["results"].as_array().unwrap().len());
            if last_save.elapsed() >= Duration::from_millis(250) {
                write("state.json", &state)?;
                last_save = std::time::Instant::now();
            }
        }
        state["state"] = json!("finished");
        write("state.json", &state)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speedtest_dns_snapshot_keeps_custom_bootstrap_and_excludes_other_settings() {
        use sockrocket_core::config::dns::DnsSettings;
        let config: Mapping = serde_yaml::from_str(
            "dns:\n  bootstrap_servers: ['192.0.2.10:1053', '[2001:db8::10]:2053']\n  timeout_secs: 4\n  hosts: ['192.0.2.3 internal.test']\n  proxy_servers: ['https://private.test/path']",
        )
        .unwrap();
        let policy = probe_dns(&config);
        assert_eq!(
            policy,
            json!({"bootstrap_servers":["192.0.2.10:1053","[2001:db8::10]:2053"],"timeout_secs":4})
        );
        let settings = DnsSettings::from_json(policy).unwrap();
        assert_eq!(settings.timeout_secs, 4);
        assert_eq!(settings.bootstrap_servers.len(), 2);
        assert_eq!(
            DnsSettings::from_json(probe_dns(&Mapping::new())).unwrap(),
            DnsSettings::default()
        );
        assert!(configure_dns(json!({"bootstrap_servers":[]}), &[]).is_err());
    }
}
