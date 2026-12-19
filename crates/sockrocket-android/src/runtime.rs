//! Shared Android proxy runtime: config, listeners, and VpnService TUN.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sockrocket_core::config::model::{AppConfig, Node, ProxyMode, Subscription};
use sockrocket_core::{
    ProxyService, Router, RoutingOutbound, SharedOutbound, TunProxy, create_outbound,
    fetch_subscription, parse_proxy_uri, parse_subscription_content, set_vpn_protect_active,
};

#[cfg(target_os = "android")]
use sockrocket_core::{proxy::tun::mtu::FALLBACK_MTU, setup_tun_routes};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub state: ConnState,
    pub status: String,
    pub nodes: Vec<Node>,
    pub selected: Option<usize>,
    pub mode: ProxyMode,
    pub log: String,
}

struct Inner {
    config: AppConfig,
    config_path: PathBuf,
    state: ConnState,
    status: String,
    log: String,
    service: Option<ProxyService>,
    tun: Option<TunProxy>,
    route_guard: Option<sockrocket_core::TunRouteGuard>,
}

static PATHS: OnceLock<PathBuf> = OnceLock::new();
static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static INNER: OnceLock<Mutex<Inner>> = OnceLock::new();
static SNAPSHOT: OnceLock<watch::Sender<Snapshot>> = OnceLock::new();
static PENDING_FD: Mutex<Option<i32>> = Mutex::new(None);
static FD_WAIT: OnceLock<tokio::sync::Notify> = OnceLock::new();
static TUN_WAIT_CANCELLED: AtomicBool = AtomicBool::new(false);
static VPN_STOPPING: AtomicBool = AtomicBool::new(false);

fn fd_wait() -> &'static tokio::sync::Notify {
    FD_WAIT.get_or_init(tokio::sync::Notify::new)
}

pub fn init_paths(data_dir: PathBuf) {
    let _ = PATHS.set(data_dir);
}

pub fn data_dir() -> PathBuf {
    PATHS
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("sockrocket-android"))
}

pub fn tokio_handle() -> Handle {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("sockrocket-android")
                .build()
                .expect("tokio runtime")
        })
        .handle()
        .clone()
}

fn inner() -> &'static Mutex<Inner> {
    INNER.get_or_init(|| {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let config_path = dir.join("config.yaml");
        let config = load_config(&config_path).unwrap_or_else(|_| AppConfig::default());
        Mutex::new(Inner {
            config,
            config_path,
            state: ConnState::Disconnected,
            status: "未连接".into(),
            log: String::new(),
            service: None,
            tun: None,
            route_guard: None,
        })
    })
}

fn snapshot_tx() -> &'static watch::Sender<Snapshot> {
    SNAPSHOT.get_or_init(|| {
        let snap = current_snapshot();
        watch::channel(snap).0
    })
}

pub fn subscribe() -> watch::Receiver<Snapshot> {
    snapshot_tx().subscribe()
}

pub fn current_snapshot() -> Snapshot {
    let guard = inner().lock().unwrap_or_else(|e| e.into_inner());
    Snapshot {
        state: guard.state,
        status: guard.status.clone(),
        nodes: guard.config.nodes.clone(),
        selected: guard.config.active_node,
        mode: guard.config.proxy_mode.clone(),
        log: guard.log.clone(),
    }
}

fn publish() {
    let _ = snapshot_tx().send(current_snapshot());
}

fn append_log(line: impl AsRef<str>) {
    let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.log.is_empty() {
        guard.log.push('\n');
    }
    guard.log.push_str(line.as_ref());
    if guard.log.len() > 16_384 {
        let drain = guard.log.len() - 12_288;
        guard.log.drain(..drain);
    }
}

fn set_status(state: ConnState, status: impl Into<String>) {
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard.state = state;
        guard.status = status.into();
    }
    publish();
}

fn load_config(path: &Path) -> Result<AppConfig> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    AppConfig::from_yaml_str(&text).context("parse config.yaml")
}

fn save_config(path: &Path, config: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_yaml::to_string(config)?;
    std::fs::write(path, text)?;
    Ok(())
}

pub fn persist() -> Result<()> {
    let guard = inner().lock().unwrap_or_else(|e| e.into_inner());
    save_config(&guard.config_path, &guard.config)
}

pub fn select_node(index: usize) -> Result<()> {
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        if index >= guard.config.nodes.len() {
            bail!("节点不存在");
        }
        guard.config.active_node = Some(index);
        save_config(&guard.config_path, &guard.config)?;
    }
    publish();
    Ok(())
}

pub fn set_mode(mode: ProxyMode) -> Result<()> {
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard.config.proxy_mode = mode;
        save_config(&guard.config_path, &guard.config)?;
    }
    publish();
    Ok(())
}

pub fn import_text(text: &str) -> Result<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("剪贴板是空的");
    }
    let mut imported = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        bail!("订阅链接请用「更新订阅」导入");
    } else if let Ok(node) = parse_proxy_uri(trimmed) {
        vec![node]
    } else {
        parse_subscription_content(trimmed, "auto").context("无法解析节点或订阅内容")?
    };
    if imported.is_empty() {
        bail!("没有解析到节点");
    }
    let added = imported.len();
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard.config.nodes.append(&mut imported);
        if guard.config.active_node.is_none() {
            guard.config.active_node = Some(0);
        }
        save_config(&guard.config_path, &guard.config)?;
    }
    append_log(format!("导入 {added} 个节点"));
    publish();
    Ok(added)
}

pub async fn import_subscription(url: &str) -> Result<usize> {
    sockrocket_core::config::subscription::validate_subscription_url(url)?;
    let sub = Subscription {
        name: "android".into(),
        url: url.trim().to_string(),
        format: "auto".into(),
        last_updated: None,
        refresh_interval_hours: 24,
        refresh_revision: String::new(),
    };
    let nodes = fetch_subscription(&sub).await?;
    let added = nodes.len();
    if added == 0 {
        bail!("订阅没有可用节点");
    }
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .config
            .subscriptions
            .retain(|item| item.url != sub.url);
        guard.config.subscriptions.push(sub);
        guard.config.nodes.extend(nodes);
        if guard.config.active_node.is_none() {
            guard.config.active_node = Some(0);
        }
        save_config(&guard.config_path, &guard.config)?;
    }
    append_log(format!("订阅导入 {added} 个节点"));
    publish();
    Ok(added)
}

/// Called from the VpnService once the service instance can protect sockets.
pub fn notify_vpn_ready() {
    set_vpn_protect_active(true);
}

/// Called from the VpnService after `establish()`.
pub fn deliver_tun_fd(fd: i32) {
    TUN_WAIT_CANCELLED.store(false, Ordering::SeqCst);
    set_vpn_protect_active(true);
    if let Ok(mut slot) = PENDING_FD.lock() {
        if let Some(previous) = slot.replace(fd) {
            close_fd(previous);
        }
    }
    fd_wait().notify_waiters();
}

pub fn notify_tun_stopped() {
    TUN_WAIT_CANCELLED.store(true, Ordering::SeqCst);
    if let Ok(mut slot) = PENDING_FD.lock() {
        if let Some(fd) = slot.take() {
            close_fd(fd);
        }
    }
    fd_wait().notify_waiters();
    set_vpn_protect_active(false);

    let connected = inner()
        .lock()
        .map(|guard| matches!(guard.state, ConnState::Connected))
        .unwrap_or(false);
    if connected && !VPN_STOPPING.swap(true, Ordering::SeqCst) {
        tokio_handle().spawn(async {
            let _ = disconnect_inner(false).await;
            VPN_STOPPING.store(false, Ordering::SeqCst);
        });
    }
}

fn close_fd(fd: i32) {
    #[cfg(unix)]
    libc_close(fd);
    #[cfg(not(unix))]
    let _ = fd;
}

#[cfg(unix)]
fn libc_close(fd: i32) {
    unsafe extern "C" {
        fn close(fd: i32) -> i32;
    }
    unsafe {
        let _ = close(fd);
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
async fn wait_for_tun_fd(timeout: Duration) -> Result<i32> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let notified = fd_wait().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if TUN_WAIT_CANCELLED.load(Ordering::SeqCst) {
            bail!("VPN 未授权或已停止");
        }
        if let Ok(mut slot) = PENDING_FD.lock()
            && let Some(fd) = slot.take()
        {
            return Ok(fd);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("等待 Android VPN 授权或 TUN 建立超时");
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(remaining) => {}
        }
    }
}

fn build_outbound(config: &AppConfig) -> Result<(SharedOutbound, Option<Arc<Router>>)> {
    let node = config
        .active_node
        .and_then(|index| config.nodes.get(index))
        .context("请先选择节点")?;
    let outbound = create_outbound(node)?;
    match config.proxy_mode {
        ProxyMode::Global => Ok((outbound, None)),
        ProxyMode::Direct => Ok((SharedOutbound::direct(), None)),
        ProxyMode::Rule => {
            let ruleset = sockrocket_core::router::rule_mode_with_builtin(
                &config.rules,
                &[],
                config.explicit_group_bindings,
                config.builtin_route,
            );
            let router = Arc::new(
                Router::new(ruleset).with_geoip(Arc::new(sockrocket_core::china_geoip_db())),
            );
            let routing = RoutingOutbound::new(router.clone(), outbound)
                .with_groups(&config.groups, &config.nodes);
            Ok((SharedOutbound(Arc::new(routing)), Some(router)))
        }
    }
}

pub async fn connect() -> Result<()> {
    {
        let guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.state, ConnState::Connecting | ConnState::Connected) {
            return Ok(());
        }
        if guard.config.nodes.is_empty() {
            bail!("请先导入节点或订阅");
        }
    }
    set_status(ConnState::Connecting, "正在启动代理…");
    append_log("开始连接");

    let config = {
        let guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard.config.clone()
    };
    let (outbound, router) = match build_outbound(&config) {
        Ok(value) => value,
        Err(error) => {
            set_status(ConnState::Error, format!("{error:#}"));
            return Err(error);
        }
    };

    let mut service = ProxyService::with_outbound(outbound.clone());
    if let Err(error) = service
        .start(&config.listen_addr, config.socks_port, config.http_port)
        .await
    {
        set_status(ConnState::Error, format!("{error:#}"));
        return Err(error);
    }

    #[cfg(target_os = "android")]
    {
        TUN_WAIT_CANCELLED.store(false, Ordering::SeqCst);
        crate::vpn::request_vpn_start();
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = router;
        let _ = service.stop().await;
        bail!("VPN TUN is only started on Android");
    }

    #[cfg(target_os = "android")]
    {
        set_status(ConnState::Connecting, "等待 VPN 授权…");
        let fd = match wait_for_tun_fd(Duration::from_secs(60)).await {
            Ok(fd) => fd,
            Err(error) => {
                let _ = service.stop().await;
                crate::vpn::request_vpn_stop();
                set_status(ConnState::Error, format!("{error:#}"));
                return Err(error);
            }
        };

        set_vpn_protect_active(true);
        let tun = match TunProxy::start_from_fd(
            fd,
            outbound,
            None,
            router,
            service.stats().clone(),
            FALLBACK_MTU,
        ) {
            Ok(tun) => tun,
            Err(error) => {
                set_vpn_protect_active(false);
                let _ = service.stop().await;
                crate::vpn::request_vpn_stop();
                set_status(ConnState::Error, format!("{error:#}"));
                return Err(error);
            }
        };
        let guard_routes = match setup_tun_routes(&tun.route_info(), &[]) {
            Ok(guard) => guard,
            Err(error) => {
                tun.stop().await;
                set_vpn_protect_active(false);
                let _ = service.stop().await;
                crate::vpn::request_vpn_stop();
                set_status(ConnState::Error, format!("{error:#}"));
                return Err(error);
            }
        };

        {
            let mut inner = inner().lock().unwrap_or_else(|e| e.into_inner());
            inner.service = Some(service);
            inner.tun = Some(tun);
            inner.route_guard = Some(guard_routes);
            inner.config.auto_connect = true;
            inner.config.tun_was_enabled = true;
            let _ = save_config(&inner.config_path, &inner.config);
        }
        append_log("VPN 已连接");
        set_status(ConnState::Connected, "已连接");
        Ok(())
    }
}

pub async fn disconnect() -> Result<()> {
    VPN_STOPPING.store(true, Ordering::SeqCst);
    let result = disconnect_inner(true).await;
    VPN_STOPPING.store(false, Ordering::SeqCst);
    result
}

async fn disconnect_inner(stop_vpn_service: bool) -> Result<()> {
    set_status(ConnState::Connecting, "正在断开…");
    let (tun, service, route_guard) = {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.tun.take(),
            guard.service.take(),
            guard.route_guard.take(),
        )
    };
    if let Some(tun) = tun {
        tun.stop().await;
    }
    if let Some(mut service) = service {
        service.stop().await;
    }
    #[cfg(target_os = "android")]
    if stop_vpn_service {
        crate::vpn::request_vpn_stop();
    }
    #[cfg(not(target_os = "android"))]
    let _ = stop_vpn_service;
    drop(route_guard);
    set_vpn_protect_active(false);
    {
        let mut guard = inner().lock().unwrap_or_else(|e| e.into_inner());
        guard.config.auto_connect = false;
        guard.config.tun_was_enabled = false;
        let _ = save_config(&guard.config_path, &guard.config);
    }
    append_log("已断开");
    set_status(ConnState::Disconnected, "未连接");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_single_ss_uri() {
        let dir = std::env::temp_dir().join(format!("sr-android-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_paths(dir.clone());
        let added = import_text("ss://YWVzLTI1Ni1nY206cGFzc3dvcmQ=@example.com:8388#demo").unwrap();
        assert_eq!(added, 1);
        let snap = current_snapshot();
        assert_eq!(snap.nodes.len(), 1);
        assert_eq!(snap.selected, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
