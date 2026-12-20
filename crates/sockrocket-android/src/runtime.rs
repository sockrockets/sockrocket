//! The VPN and the catalog live for the lifetime of the process, independently
//! of any Activity. UI snapshots contain display data, never node credentials.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{Result, anyhow, ensure};
use sockrocket_core::{AppConfig, ProxyMode, SharedOutbound, SwappableOutbound};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::{catalog, probe};
mod session;
pub use session::{connect, disconnect, retry_verification};
#[cfg(target_os = "android")]
pub use session::{deliver_tun_fd, notify_tun_stopped};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Check {
    #[default]
    Idle,
    Checking,
    Unreachable,
    Ok(u32),
}

#[derive(Debug, Clone, Default)]
pub struct Traffic {
    pub elapsed: u64,
    pub active: u64,
    pub sent: u64,
    pub received: u64,
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub protocol: &'static str,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub label: String,
    pub updated: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct SubscriptionPreview {
    pub secure: bool,
    pub host: String,
}

impl SubscriptionPreview {
    fn from_url(input: &str) -> Option<Self> {
        sockrocket_core::config::subscription::validate_subscription_url(input).ok()?;
        let url = url::Url::parse(input).ok()?;
        Some(Self {
            secure: url.scheme() == "https",
            host: url.host_str()?.to_owned(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: ConnState,
    pub status: String,
    pub nodes: Arc<Vec<Row>>,
    pub selected: Option<usize>,
    pub mode: ProxyMode,
    pub sources: Arc<Vec<Source>>,
    pub revision: u64,
    pub search: String,
    pub notice: String,
    pub busy: bool,
    pub confirm_url: Option<SubscriptionPreview>,
    pub check: Check,
    pub traffic: Traffic,
    pub latencies: Arc<Vec<Check>>,
    pub probing: bool,
    pub completed: usize,
    pub log: Arc<VecDeque<String>>,
}

impl Snapshot {
    pub(crate) fn new(config: &AppConfig) -> Self {
        Self {
            state: ConnState::Disconnected,
            status: "未连接".into(),
            nodes: Arc::new(
                config
                    .nodes
                    .iter()
                    .enumerate()
                    .map(|(i, n)| Row {
                        name: display_name(&n.name, "节点", i),
                        protocol: n.protocol.name(),
                    })
                    .collect(),
            ),
            selected: config.active_node,
            mode: config.proxy_mode.clone(),
            sources: Arc::new(
                config
                    .subscriptions
                    .iter()
                    .enumerate()
                    .map(|(i, sub)| Source {
                        label: {
                            let name = display_name(&sub.name, "订阅", i);
                            match SubscriptionPreview::from_url(&sub.url) {
                                Some(preview) => format!("{name} · {}", preview.host),
                                None => name,
                            }
                        },
                        updated: sub.last_updated,
                    })
                    .collect(),
            ),
            revision: 0,
            search: String::new(),
            notice: String::new(),
            busy: false,
            confirm_url: None,
            check: Check::Idle,
            traffic: Traffic::default(),
            latencies: Arc::new(vec![Check::Idle; config.nodes.len()]),
            probing: false,
            completed: 0,
            log: Arc::default(),
        }
    }

    pub fn filtered_indices(&self, fastest_first: bool) -> Vec<usize> {
        let query = self.search.trim().to_lowercase();
        let mut indices: Vec<_> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                (query.is_empty()
                    || n.name.to_lowercase().contains(&query)
                    || n.protocol.contains(&query)
                    || matches!(
                        (query.as_str(), n.protocol),
                        ("hy2", "hysteria2") | ("shadowsocks", "ss") | ("wg", "wireguard")
                    ))
                .then_some(i)
            })
            .collect();
        if fastest_first {
            indices.sort_by_key(|i| match self.latencies[*i] {
                Check::Ok(ms) => (0, ms),
                Check::Unreachable => (2, 0),
                _ => (1, 0),
            });
        }
        indices
    }
}

fn display_name(text: &str, fallback: &str, index: usize) -> String {
    let text = text.trim();
    if text.is_empty() || text.contains("://") || text.to_ascii_lowercase().contains("token=") {
        format!("{fallback} {}", index + 1)
    } else {
        text.chars().filter(|c| !c.is_control()).take(128).collect()
    }
}

struct Inner {
    path: Option<PathBuf>,
    config: Arc<AppConfig>,
    view: Snapshot,
    pending_url: Option<String>,
    session: Option<session::Session>,
    live: Option<Arc<SwappableOutbound>>,
    verify_job: Option<AbortHandle>,
    verify_id: u64,
    probe_job: Option<AbortHandle>,
    probe_id: u64,
    started: Instant,
}

impl Inner {
    fn load(path: Option<PathBuf>) -> Self {
        let config = path.as_ref().and_then(|p| catalog::load(p).ok());
        let writable = config.is_some();
        let config = config.unwrap_or_default();
        let mut view = Snapshot::new(&config);
        if !writable {
            view.state = ConnState::Error;
            view.status = "无法读取本地配置，原文件已保留".into();
            view.notice = "请检查存储空间和应用权限后重启".into();
        }
        Self {
            path: path.filter(|_| writable),
            config: Arc::new(config),
            view,
            pending_url: None,
            session: None,
            live: None,
            verify_job: None,
            verify_id: 0,
            probe_job: None,
            probe_id: 0,
            started: Instant::now(),
        }
    }

    fn log(&mut self, text: &str) {
        let lines = Arc::make_mut(&mut self.view.log);
        if lines.len() >= 120 {
            lines.pop_front();
        }
        let seconds = self.started.elapsed().as_secs();
        lines.push_back(format!(
            "{:02}:{:02}   {}",
            seconds / 60,
            seconds % 60,
            text.chars().take(160).collect::<String>()
        ));
    }

    fn publish(&self) {
        snapshots().send_replace(self.view.clone());
    }

    fn cancel_probe(&mut self) {
        self.probe_id = self.probe_id.wrapping_add(1);
        if let Some(task) = self.probe_job.take() {
            task.abort();
        }
        self.view.probing = false;
    }

    fn finish_change(&mut self, message: String) {
        self.view.busy = false;
        self.log(&message);
        self.view.notice = message;
        self.publish();
    }
}

static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();
static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static INNER: OnceLock<Mutex<Inner>> = OnceLock::new();
static SNAPSHOTS: OnceLock<watch::Sender<Snapshot>> = OnceLock::new();

pub fn init_paths(dir: PathBuf) {
    let _ = CONFIG_PATH.set(dir.join("config.yaml"));
}

pub fn tokio_handle() -> Handle {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(
                    std::thread::available_parallelism().map_or(2, |v| v.get().clamp(2, 6)),
                )
                .enable_all()
                .thread_name("sockrocket-android")
                .build()
                .expect("tokio runtime")
        })
        .handle()
        .clone()
}

fn inner() -> MutexGuard<'static, Inner> {
    INNER
        .get_or_init(|| Mutex::new(Inner::load(CONFIG_PATH.get().cloned())))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn snapshots() -> &'static watch::Sender<Snapshot> {
    SNAPSHOTS.get_or_init(|| watch::channel(Snapshot::new(&AppConfig::default())).0)
}

pub fn subscribe() -> watch::Receiver<Snapshot> {
    let state = inner();
    state.publish();
    snapshots().subscribe()
}

pub fn current_snapshot() -> Snapshot {
    inner().view.clone()
}

pub fn set_search(query: String) {
    let mut state = inner();
    state.view.search = query.trim().chars().take(128).collect();
    state.publish();
}

pub fn clear_log() {
    let mut state = inner();
    state.view.log = Arc::default();
    state.publish();
}

pub fn message(text: impl Into<String>) {
    let mut state = inner();
    state.view.notice = text.into();
    state.publish();
}

/// Only indices belonging to the catalog that produced the rendered row may
/// be acted on. An old click must not remove a different node after refresh.
pub enum Change {
    Select(usize, u64),
    Mode(ProxyMode),
    Remove(usize, u64),
    RemoveSource(usize, u64),
    Refresh(usize, u64),
    Import(String),
    Subscribe(String),
}

pub fn change(action: Change) {
    let (config, path, updating) = {
        let mut s = inner();
        if s.view.busy {
            return;
        }
        let Some(path) = s.path.clone() else {
            s.finish_change("本地配置不可用，未覆盖原文件".into());
            return;
        };
        if matches!(
            s.view.state,
            ConnState::Connecting | ConnState::Disconnecting
        ) {
            s.finish_change("请等待连接操作完成，或先取消连接".into());
            return;
        }
        let (revision, progress) = match &action {
            Change::Select(_, r) => (*r, "正在选择节点…"),
            Change::Remove(_, r) => (*r, "正在移除节点…"),
            Change::Mode(_) => (s.view.revision, "正在切换模式…"),
            Change::Refresh(_, r) => (*r, "正在更新订阅…"),
            Change::RemoveSource(_, r) => (*r, "正在移除订阅…"),
            Change::Import(_) => (s.view.revision, "正在解析节点…"),
            Change::Subscribe(_) => (s.view.revision, "正在获取订阅…"),
        };
        if s.view.revision != revision {
            s.finish_change("列表已更新，请重新选择".into());
            return;
        }
        s.view.busy = true;
        s.view.notice = progress.into();
        s.publish();
        (s.config.clone(), path, s.live.is_some())
    };
    tokio_handle().spawn(async move {
        let result = prepare_change(action, config, path, updating).await;
        let mut s = inner();
        match result {
            Ok((config, update, message, catalog_changed)) => {
                if let Some((outbound, dns)) = update
                    && let Some(live) = &s.live
                {
                    live.publish(outbound, dns);
                    s.schedule_verification();
                }
                if catalog_changed {
                    s.cancel_probe();
                    let rows = Snapshot::new(&config);
                    s.view.nodes = rows.nodes;
                    s.view.sources = rows.sources;
                    s.view.latencies = rows.latencies;
                    s.view.completed = 0;
                    s.view.revision = s.view.revision.wrapping_add(1);
                    s.view.search.clear();
                }
                s.view.selected = config.active_node;
                s.view.mode = config.proxy_mode.clone();
                s.config = Arc::new(config);
                s.finish_change(message);
            }
            Err(error) => s.finish_change(error.to_string()),
        }
    });
}

type Exit = (SharedOutbound, Arc<sockrocket_core::DnsConfig>);

async fn prepare_change(
    action: Change,
    config: Arc<AppConfig>,
    path: PathBuf,
    updating: bool,
) -> Result<(AppConfig, Option<Exit>, String, bool)> {
    // One change holds the edit slot from lookup through commit, so a later
    // refresh or deletion can never be overwritten by an earlier download.
    let download = match &action {
        Change::Refresh(index, _) => Some(
            catalog::download(
                &config
                    .subscriptions
                    .get(*index)
                    .ok_or_else(|| anyhow!("订阅已移除"))?
                    .url,
            )
            .await?,
        ),
        Change::Subscribe(url) => Some(catalog::download(url).await?),
        _ => None,
    };
    tokio::task::spawn_blocking(move || {
        let mut next = (*config).clone();
        let catalog_changed = !matches!(&action, Change::Select(..) | Change::Mode(_));
        let message = match action {
            Change::Select(index, _) => {
                ensure!(index < next.nodes.len(), "节点不存在");
                next.active_node = Some(index);
                if next.proxy_mode == ProxyMode::Direct {
                    "节点已选中，当前为直连模式".to_owned()
                } else if updating {
                    "已切换节点，新连接将使用所选节点".into()
                } else {
                    "已选择节点".into()
                }
            }
            Change::Mode(mode) => {
                next.proxy_mode = mode;
                "分流模式已更新".into()
            }
            Change::Remove(index, _) => {
                ensure!(
                    !updating
                        || next.proxy_mode == ProxyMode::Direct
                        || next.active_node != Some(index),
                    "请先切换节点或断开 VPN"
                );
                catalog::remove_node(&mut next, index)?;
                "节点已移除".into()
            }
            Change::RemoveSource(index, _) => {
                catalog::remove_subscription(&mut next, index)?;
                "已移除订阅，原有节点已保留".into()
            }
            Change::Import(text) => catalog::import_text(&mut next, &text)?,
            Change::Refresh(..) | Change::Subscribe(_) => catalog::apply_subscription(
                &mut next,
                download.ok_or_else(|| anyhow!("未收到订阅数据"))?,
            )?,
        };
        ensure!(
            !updating || next.proxy_mode == ProxyMode::Direct || next.active_node.is_some(),
            "代理模式需要可用节点，请先选择节点或断开 VPN"
        );
        let update = if updating {
            Some(session::build_exit(&next)?)
        } else {
            None
        };
        next.auto_connect = false;
        next.tun_was_enabled = false;
        catalog::save(&path, &next)?;
        if updating && catalog_changed {
            session::install_bootstrap(&next)?;
        }
        Ok((next, update, message, catalog_changed))
    })
    .await
    .map_err(|_| anyhow!("配置更新失败，请重试"))?
}

pub fn deliver_import_file(result: Result<String, String>) {
    match result {
        Err(error) => message(error),
        Ok(text) => {
            let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
            if trimmed.len() > sockrocket_core::config::subscription::MAX_SUBSCRIPTION_BYTES {
                message("导入内容超过 8 MiB");
            } else if trimmed.is_empty() {
                message("未找到可导入的文本");
            } else if trimmed.split_once("://").is_some_and(|(scheme, _)| {
                matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http")
            }) {
                let Some(preview) = SubscriptionPreview::from_url(trimmed) else {
                    message("订阅链接无效，请检查后重试");
                    return;
                };
                let mut s = inner();
                s.pending_url = Some(trimmed.to_owned());
                s.view.confirm_url = Some(preview);
                s.view.notice.clear();
                s.publish();
            } else {
                change(Change::Import(text));
            }
        }
    }
}

pub fn confirm_subscription(accept: bool) {
    let url = {
        let mut s = inner();
        s.view.confirm_url = None;
        let url = s.pending_url.take();
        s.publish();
        url
    };
    if accept && let Some(url) = url {
        change(Change::Subscribe(url));
    }
}

pub fn toggle_probe() {
    let mut s = inner();
    if s.view.probing {
        s.cancel_probe();
        s.view.notice = "测速已停止，保留已完成的结果".into();
    } else if !s.view.nodes.is_empty() {
        s.cancel_probe();
        let id = s.probe_id;
        let config = s.config.clone();
        s.view.completed = 0;
        s.view.latencies = Arc::new(vec![Check::Idle; s.view.nodes.len()]);
        s.view.probing = true;
        s.view.notice.clear();
        let task = tokio_handle().spawn(async move {
            probe::run(Arc::new(config.nodes.clone()), move |index, latency| {
                let mut s = inner();
                if s.probe_id != id {
                    return;
                }
                Arc::make_mut(&mut s.view.latencies)[index] =
                    latency.map_or(Check::Unreachable, Check::Ok);
                s.view.completed += 1;
                // Coalesce results for large subscriptions.
                if s.view.completed.is_multiple_of(6) {
                    s.publish();
                }
            })
            .await;
            let mut s = inner();
            if s.probe_id == id {
                s.view.probing = false;
                s.probe_job = None;
                s.log("节点测速完成，未更改所选节点");
                s.publish();
            }
        });
        s.probe_job = Some(task.abort_handle());
    }
    s.publish();
}

#[cfg(test)]
mod tests {
    use super::*;

    const URIS: &str = "trojan://fixture@one.invalid:443#One\ntrojan://fixture@two.invalid:443#Two";
    fn fixture() -> AppConfig {
        let mut config = AppConfig::default();
        catalog::import_text(&mut config, URIS).unwrap();
        config
    }

    #[test]
    fn sorting_and_search_keep_original_node_ids_and_selection() {
        let mut view = Snapshot::new(&fixture());
        Arc::make_mut(&mut view.nodes).extend([
            Row {
                name: "香港 A".into(),
                protocol: "hysteria2",
            },
            Row {
                name: "香港 B".into(),
                protocol: "ss",
            },
            Row {
                name: "新加坡".into(),
                protocol: "hysteria2",
            },
        ]);
        view.latencies = Arc::new(vec![
            Check::Unreachable,
            Check::Ok(35),
            Check::Ok(12),
            Check::Idle,
            Check::Ok(12),
        ]);
        assert_eq!(view.filtered_indices(true), [2, 4, 1, 3, 0]);
        assert_eq!(view.filtered_indices(false), [0, 1, 2, 3, 4]);
        for (query, expected) in [
            ("  香港 ", vec![2, 3]),
            ("HY2", vec![2, 4]),
            ("Shadowsocks", vec![3]),
            ("tWo", vec![1]),
            ("no results", vec![]),
        ] {
            view.search = query.into();
            assert_eq!(view.filtered_indices(true), expected);
        }
        assert_eq!(view.selected, Some(0));
    }

    #[test]
    fn subscription_review_excludes_credentials_paths_and_tokens() {
        let url = "https://alice:secret@one.invalid/secret?token=secret#secret";
        let preview = SubscriptionPreview::from_url(url).unwrap();
        assert!(preview.secure);
        assert_eq!(preview.host, "one.invalid");
        assert!(
            !SubscriptionPreview::from_url("http://one.invalid/path")
                .unwrap()
                .secure
        );
        assert!(
            SubscriptionPreview::from_url("https://one.invalid/\nhttps://two.invalid").is_none()
        );
        assert_eq!(display_name(url, "订阅", 0), "订阅 1");
        assert_eq!(display_name("ToKeN=secret", "节点", 1), "节点 2");
    }

    #[test]
    fn chinese_log_entries_are_bounded_without_splitting_utf8() {
        let mut state = Inner::load(None);
        for _ in 0..130 {
            state.log(&"中文".repeat(200));
        }
        assert_eq!(state.view.log.len(), 120);
        assert!(state.view.log[0].ends_with(&"中文".repeat(80)));
    }

    #[tokio::test]
    async fn connected_edits_prepare_a_new_exit_and_protect_the_active_node() {
        let path =
            std::env::temp_dir().join(format!("sockrocket-live-edit-{}", std::process::id()));
        let file = path.join("config.yaml");
        let config = Arc::new(fixture());
        let (selected, exit, _, updated) =
            prepare_change(Change::Select(1, 0), config.clone(), file.clone(), true)
                .await
                .unwrap();
        assert!(exit.is_some());
        assert!(!updated);
        assert_eq!(selected.active_node, Some(1));
        assert_eq!(catalog::load(&file).unwrap().active_node, Some(1));
        assert_eq!(config.active_node, Some(0));
        let selected = Arc::new(selected);
        assert!(
            prepare_change(Change::Remove(1, 0), selected.clone(), file.clone(), true)
                .await
                .is_err()
        );
        assert_eq!(catalog::load(&file).unwrap().nodes.len(), 2);
        let (direct, exit, _, _) = prepare_change(
            Change::Mode(ProxyMode::Direct),
            selected,
            file.clone(),
            true,
        )
        .await
        .unwrap();
        assert!(exit.is_some());
        assert_eq!(direct.proxy_mode, ProxyMode::Direct);
        assert_eq!(catalog::load(&file).unwrap().proxy_mode, ProxyMode::Direct);
        assert!(
            prepare_change(Change::Select(1, 0), config, file.join("invalid"), true)
                .await
                .is_err()
        );
        std::fs::remove_dir_all(path).unwrap();
    }
}
