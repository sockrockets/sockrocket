//! One owner runs each VPN from permission request through final shutdown.
//! Activity callbacks only signal the owner. They never tear down a newer VPN.
use super::*;
use sockrocket_core::{Router, RoutingOutbound, create_outbound};
#[cfg(target_os = "android")]
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
#[cfg(any(target_os = "android", test))]
use tokio::sync::oneshot;

pub(super) struct Session {
    id: u64,
    stop: watch::Sender<Option<i32>>,
    #[cfg(target_os = "android")]
    fd: Option<oneshot::Sender<OwnedFd>>,
}

fn stop_signal(session: &mut Session, id: u64, reason: i32) -> bool {
    if session.id != id || session.stop.borrow().is_some() {
        return false;
    }
    session.stop.send_replace(Some(reason));
    #[cfg(target_os = "android")]
    session.fd.take();
    true
}

fn request_stop(id: Option<u64>, reason: i32) {
    let mut s = inner();
    if let Some(session) = s.session.as_mut()
        && stop_signal(session, id.unwrap_or(session.id), reason)
    {
        s.cancel_verification();
        s.view.state = ConnState::Disconnecting;
        s.view.status = "正在断开…".into();
        s.publish();
    }
}

pub fn disconnect() {
    request_stop(None, 0);
}

#[cfg(target_os = "android")]
pub fn notify_tun_stopped(id: u64, reason: i32) {
    request_stop(Some(id), reason);
}

#[cfg(any(target_os = "android", test))]
fn offer_fd<T>(expected: u64, id: u64, slot: &mut Option<oneshot::Sender<T>>, fd: T) -> bool {
    expected == id && slot.take().is_some_and(|tx| tx.send(fd).is_ok())
}

#[cfg(target_os = "android")]
pub fn deliver_tun_fd(id: u64, raw: i32) -> bool {
    if raw < 0 {
        return false;
    }
    // SAFETY: VpnService transfers sole ownership via ParcelFileDescriptor.detachFd().
    // The owned descriptor closes even for a late or duplicate callback.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut s = inner();
    s.session
        .as_mut()
        .is_some_and(|session| offer_fd(session.id, id, &mut session.fd, fd))
}

pub(super) fn build_exit(config: &AppConfig) -> Result<Exit> {
    let settings = config.dns.clone().unwrap_or_default();
    let dns = settings
        .resolver_for_app(config)
        .map_err(|_| anyhow!("DNS 配置无效，无法应用"))?;
    let outbound = if config.proxy_mode == ProxyMode::Direct {
        SharedOutbound::direct()
    } else {
        let node = config
            .active_node
            .and_then(|i| config.nodes.get(i))
            .ok_or_else(|| anyhow!("请先选择节点"))?;
        let exit =
            create_outbound(node).map_err(|_| anyhow!("无法使用该节点，请检查配置或换一个节点"))?;
        if config.proxy_mode == ProxyMode::Global {
            exit
        } else {
            let shared = config
                .device_rule_groups
                .iter()
                .filter(|r| r.source.is_empty())
                .cloned()
                .collect::<Vec<_>>();
            let rules = sockrocket_core::router::rule_mode_with_builtin(
                &config.rules,
                &shared,
                config.explicit_group_bindings,
                config.builtin_route,
            );
            let router = Router::new(rules).with_geoip(Arc::new(sockrocket_core::china_geoip_db()));
            SharedOutbound(Arc::new(
                RoutingOutbound::new(Arc::new(router), exit)
                    .with_groups(&config.groups, &config.nodes),
            ))
        }
    };
    Ok((outbound, Arc::new(dns)))
}

// resolver_for_app() already validated the same settings. Only commit the
// process-wide list of bootstrap hosts after the new catalog is durable.
pub(super) fn install_bootstrap(config: &AppConfig) -> Result<()> {
    sockrocket_core::dns::configure_bootstrap(
        &config.dns.clone().unwrap_or_default(),
        config.nodes.iter().map(|n| n.server.clone()),
    )
    .map_err(|_| anyhow!("无法初始化 DNS，请检查配置"))
}

impl Inner {
    fn cancel_verification(&mut self) {
        self.verify_id = self.verify_id.wrapping_add(1);
        if let Some(job) = self.verify_job.take() {
            job.abort();
        }
        self.view.check = Check::Idle;
    }

    pub(super) fn schedule_verification(&mut self) {
        self.cancel_verification();
        if self.view.state != ConnState::Connected {
            return;
        }
        let Some(exit) = self.live.as_ref().map(|live| live.current()) else {
            return;
        };
        let id = self.verify_id;
        self.view.check = Check::Checking;
        let task = tokio_handle().spawn(async move {
            let result = probe::verify(&exit).await;
            let mut s = inner();
            if s.verify_id != id || s.view.state != ConnState::Connected {
                return;
            }
            s.verify_job = None;
            s.view.check = result.map_or(Check::Unreachable, Check::Ok);
            s.log(if result.is_some() {
                "出口验证通过"
            } else {
                "出口验证未通过，可重试或切换节点"
            });
            s.publish();
        });
        self.verify_job = Some(task.abort_handle());
    }
}

pub fn retry_verification() {
    let mut s = inner();
    if s.view.state == ConnState::Connected && s.view.check != Check::Checking {
        s.schedule_verification();
        s.publish();
    }
}

#[cfg(not(target_os = "android"))]
pub fn connect() {
    message("VPN 仅在 Android 设备上可用");
}

#[cfg(target_os = "android")]
pub fn connect() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut s = inner();
    if s.session.is_some() || s.view.busy {
        return;
    }
    if s.config.proxy_mode != ProxyMode::Direct && s.config.active_node.is_none() {
        s.finish_change("请先选择节点".into());
        return;
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    let (stop, mut cancelled) = watch::channel(None);
    s.session = Some(Session {
        id,
        fd: Some(tx),
        stop,
    });
    s.view.notice.clear();
    s.view.state = ConnState::Connecting;
    s.view.status = "正在准备 VPN…".into();
    s.view.traffic = Traffic::default();
    s.log("开始连接");
    s.publish();
    let config = s.config.clone();
    tokio_handle().spawn(async move {
        let result = drive(id, config, rx, &mut cancelled).await;
        crate::vpn::request_vpn_stop(id);
        sockrocket_core::set_vpn_protect_active(false);
        let mut s = inner();
        if s.session.as_ref().map(|session| session.id) != Some(id) {
            return;
        }
        s.cancel_verification();
        s.session = None;
        s.live = None;
        let error = match *cancelled.borrow() {
            Some(0) => None,
            Some(1) => Some("未获 VPN 授权，点连接可重新申请"),
            Some(2) => Some("系统已撤销 VPN，请检查其他 VPN 应用"),
            Some(3) => Some("无法启动 VPN 服务，请重试"),
            Some(_) => Some("VPN 服务已停止，请重新连接"),
            None => result.err(),
        };
        s.view.state = if error.is_some() {
            ConnState::Error
        } else {
            ConnState::Disconnected
        };
        s.view.status = error.unwrap_or("未连接").into();
        s.view.traffic = Traffic::default();
        s.log(error.unwrap_or("已断开"));
        s.publish();
    });
}

#[cfg(target_os = "android")]
async fn drive(
    id: u64,
    config: Arc<AppConfig>,
    fd: oneshot::Receiver<OwnedFd>,
    cancelled: &mut watch::Receiver<Option<i32>>,
) -> Result<(), &'static str> {
    use sockrocket_core::{
        ProxyService, ProxyState, TunProxy, proxy::tun::mtu, set_vpn_protect_active,
        setup_tun_routes,
    };
    use std::time::Duration;
    let mtu = config.tun_mtu.unwrap_or(mtu::FALLBACK_MTU);
    mtu::validate(mtu).map_err(|_| "MTU 超出范围")?;
    // The Android local listeners must never be exposed to the LAN.
    if config.http_port == 0 || config.socks_port == 0 || config.http_port == config.socks_port {
        return Err("本地代理端口配置无效");
    }
    {
        let mut s = inner();
        if s.view.state != ConnState::Connecting {
            return Ok(());
        }
        s.view.status = "等待系统 VPN 授权…".into();
        s.publish();
    }
    // Do not open local proxy ports or warm outbound connections before
    // Android grants consent. Any early return drops the owned descriptor.
    crate::vpn::request_vpn_start(id, mtu).map_err(|_| "无法请求 VPN 授权，请重新打开应用")?;
    let fd = tokio::select! {
        biased;
        _ = cancelled.changed() => return Ok(()),
        received = tokio::time::timeout(Duration::from_secs(60), fd) =>
            received.map_err(|_| "等待 VPN 授权超时，请重试")?.map_err(|_| "VPN 授权已取消")?,
    };
    {
        let mut s = inner();
        if s.view.state != ConnState::Connecting {
            return Ok(());
        }
        s.view.status = "正在启动网络转发…".into();
        s.publish();
    }
    set_vpn_protect_active(true);
    install_bootstrap(&config).map_err(|_| "DNS 配置无效，请检查设置")?;
    let (outbound, dns) =
        build_exit(&config).map_err(|_| "节点或 DNS 配置无效，请切换节点后重试")?;
    let live = Arc::new(SwappableOutbound::new(outbound.clone()));
    live.publish(outbound, dns);
    let shared = SharedOutbound(live.clone());
    let mut proxy = ProxyService::with_outbound(shared.clone());
    tokio::select! {
        biased;
        _ = cancelled.changed() => return Ok(()),
        status = proxy.start("127.0.0.1", config.socks_port, config.http_port) =>
            status.map_err(|_| "本地端口被占用，请关闭其他代理后重试")?,
    }
    let result = async {
        let mut tun = TunProxy::start_from_fd(
            fd.into_raw_fd(),
            shared,
            None,
            None,
            proxy.stats().clone(),
            mtu,
        )
        .map_err(|_| "无法启动 VPN 隧道，请重新连接")?;
        let routes = match setup_tun_routes(&tun.route_info(), &[]) {
            Ok(guard) => guard,
            Err(_) => {
                tun.stop().await;
                return Err("VPN 路由初始化失败");
            }
        };
        let mut unexpected = tun.take_unexpected_exit();
        let mut listener = proxy.subscribe_state();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let started = Instant::now();
        let mut prev = (started, 0, 0);
        {
            let mut s = inner();
            if s.view.state == ConnState::Connecting {
                s.live = Some(live);
                s.view.status = "VPN 已连接".into();
                s.view.state = ConnState::Connected;
                s.log("VPN 隧道已建立");
                s.schedule_verification();
                s.publish();
            }
        }
        let outcome = loop {
            if matches!(
                *listener.borrow(),
                ProxyState::Error(_) | ProxyState::Disconnected
            ) {
                break Err("本地代理已停止，请重新连接");
            }
            tokio::select! {
                biased;
                _ = cancelled.changed() => break Ok(()),
                _ = async {
                    if let Some(rx) = unexpected.as_mut() { let _ = rx.await; }
                    else { std::future::pending::<()>().await; }
                } => break Err("隧道意外退出，请重新连接"),
                result = listener.changed() => if result.is_err() { break Err("本地代理已退出"); },
                _ = interval.tick() => {
                    let stats = proxy.stats();
                    let now = Instant::now();
                    let sent = stats.bytes_sent();
                    let received = stats.bytes_received();
                    let elapsed = now.duration_since(prev.0).as_secs_f64().max(1.0);
                    let mut s = inner();
                    s.view.traffic = Traffic {
                        elapsed: started.elapsed().as_secs(), active: stats.active_connections(),
                        sent, received, up: (sent.saturating_sub(prev.1) as f64 / elapsed) as u64,
                        down: (received.saturating_sub(prev.2) as f64 / elapsed) as u64,
                    };
                    prev = (now, sent, received);
                    s.publish();
                }
            }
        };
        tun.stop().await;
        drop(routes);
        outcome
    }
    .await;
    proxy.stop().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_callbacks_cannot_replace_a_pending_descriptor() {
        let (tx, mut rx) = oneshot::channel();
        let mut slot = Some(tx);
        assert!(!offer_fd(5, 4, &mut slot, 11));
        assert!(offer_fd(5, 5, &mut slot, 12));
        assert!(!offer_fd(5, 5, &mut slot, 13));
        assert_eq!(rx.try_recv(), Ok(12));
        let (tx, rx) = oneshot::channel();
        drop(rx);
        assert!(!offer_fd(5, 5, &mut Some(tx), 14));
    }

    #[test]
    fn cancellation_is_scoped_and_preserves_the_first_reason() {
        let (stop, rx) = watch::channel(None);
        let mut session = Session {
            id: 7,
            stop,
            #[cfg(target_os = "android")]
            fd: None,
        };
        assert!(!stop_signal(&mut session, 6, 2));
        assert!(stop_signal(&mut session, 7, 1));
        assert!(!stop_signal(&mut session, 7, 4));
        assert_eq!(*rx.borrow(), Some(1));
    }
}
