#[cfg(test)]
use std::net::SocketAddr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use etherparse::{Icmpv4Header, Icmpv6Header};
use ipstack::{IpNumber, IpStackConfig, IpStackStream, TcpConfig, TcpOptions};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tun::AbstractDevice;

use super::connector::{SharedOutbound, connect_upstream};
use super::relay::relay_with_pressure;
use super::routing::RoutingState;
use crate::dns::DnsResolver;
use crate::dns::fakeip::FakeIpPool;
use crate::router::Router;

#[cfg(test)]
mod cdn_routing_tests;
mod gateway;
pub mod mtu;

// ─── Global TUN exit state for emergency cleanup ───

/// Saved state for emergency route restoration when the process exits.
#[derive(Clone, Serialize, Deserialize)]
struct TunExitState {
    // Identifies a live guard after rapid stop/start. Never reused from disk.
    #[serde(skip)]
    session: usize,
    // Older Linux journals predate the two /1 routes.
    #[serde(default)]
    tun_name: String,
    scoped_default_v4: bool,
    orig_gateway: Ipv4Addr,
    orig_iface: String,
    bypass_ips: Vec<Ipv4Addr>,
    /// IPv6 routing state; `None` when TUN ran in IPv4-only mode.
    v6: Option<TunV6ExitState>,
}

/// IPv6 half of the saved TUN routing state.
#[derive(Clone, Serialize, Deserialize)]
struct TunV6ExitState {
    /// The host's original IPv6 default gateway (used for bypass routes and,
    /// on macOS, for restoring the original default route).
    orig_gateway: Ipv6Addr,
    /// Interface (name) that carried the original IPv6 default route.
    orig_iface: String,
    /// The TUN device's virtual IPv6 gateway (fd9a:4c2e:17b0::1).
    /// Read on Linux/macOS teardown; on Windows routes are deleted by
    /// interface + prefix instead.
    #[allow(dead_code)]
    tun_gateway: Ipv6Addr,
    /// TUN device name (needed to delete the v6 default route on Windows/Linux).
    #[allow(dead_code)] // read under cfg(linux/windows) restore paths
    tun_name: String,
    bypass_ips: Vec<Ipv6Addr>,
}

static TUN_EXIT_STATE: std::sync::OnceLock<std::sync::Mutex<Option<TunExitState>>> =
    std::sync::OnceLock::new();

fn tun_exit_state() -> &'static std::sync::Mutex<Option<TunExitState>> {
    TUN_EXIT_STATE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Disk copy of [`TunExitState`] so a killed process can still be cleaned up
/// on the next launch. Memory alone disappears with the process.
static ROUTE_JOURNAL_PATH: std::sync::OnceLock<std::sync::Mutex<Option<std::path::PathBuf>>> =
    std::sync::OnceLock::new();

fn route_journal_slot() -> &'static std::sync::Mutex<Option<std::path::PathBuf>> {
    ROUTE_JOURNAL_PATH.get_or_init(|| std::sync::Mutex::new(None))
}

/// Remember where to store the route snapshot. Call before TUN setup.
pub fn set_route_journal_path(path: std::path::PathBuf) {
    if let Ok(mut slot) = route_journal_slot().lock() {
        *slot = Some(path);
    }
}

fn route_journal_path() -> Option<std::path::PathBuf> {
    route_journal_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

#[derive(Serialize, Deserialize)]
struct RouteJournal {
    owner_pid: u32,
    state: TunExitState,
}

/// Serialize changes with the guardian as well as normal and emergency stop.
/// Some library callers don't configure a journal, hence the process lock.
fn route_lock() -> Result<(std::sync::MutexGuard<'static, ()>, Option<std::fs::File>)> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let file = route_journal_path()
        .as_ref()
        .map(|path| crate::managed_proxy::journal_lock(path))
        .transpose()?;
    Ok((guard, file))
}

fn save_tun_exit_state(state: &TunExitState) -> Result<()> {
    // Keep in-memory rollback possible even if the disk write fails.
    *tun_exit_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state.clone());
    let Some(path) = route_journal_path() else {
        return Ok(());
    };
    let journal = RouteJournal {
        owner_pid: std::process::id(),
        state: state.clone(),
    };
    crate::config::storage::atomic_write_private(&path, &serde_yaml::to_string(&journal)?, false)
        .context("Could not record TUN route ownership")
}

fn clear_tun_exit_state() {
    if let Ok(mut guard) = tun_exit_state().lock() {
        *guard = None;
    }
    if let Some(path) = route_journal_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// True when `pid` still looks like a running Sockrocket process.
/// A reused pid that belongs to something else is treated as gone so a
/// crash can still restore routes.
fn foreign_owner_alive(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(unix)]
    {
        if let Ok(output) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            && output.status.success()
        {
            let comm = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
            return comm.contains("sockrocket");
        }
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        return windows_process_alive(pid);
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(windows)]
fn windows_process_alive(pid: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            false
        } else {
            CloseHandle(handle);
            true
        }
    }
}

fn take_exit_state(exited_owner: Option<u32>) -> Option<TunExitState> {
    if let Ok(mut guard) = tun_exit_state().lock()
        && let Some(state) = guard.take()
    {
        return Some(state);
    }
    let path = route_journal_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                "could not read TUN route journal {}: {error}",
                path.display()
            );
            return None;
        }
    };
    let journal = match serde_yaml::from_str::<RouteJournal>(&text) {
        Ok(journal) => journal,
        Err(error) => {
            tracing::warn!("discarding unreadable TUN route journal: {error}");
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    if exited_owner != Some(journal.owner_pid) && foreign_owner_alive(journal.owner_pid) {
        tracing::info!(
            "TUN routes are still owned by running process {}",
            journal.owner_pid
        );
        return None;
    }
    // A normal desktop launch can read the recovery record but cannot
    // change privileged routes. Preserve it for the elevated recovery rather
    // than deleting the only snapshot after permission-denied commands.
    #[cfg(unix)]
    if !unix_is_root() {
        tracing::warn!(
            "TUN route recovery requires administrator privileges; recovery record retained"
        );
        return None;
    }
    #[cfg(windows)]
    if windows_is_elevated() != Some(true) {
        tracing::warn!(
            "TUN route recovery requires administrator privileges; recovery record retained"
        );
        return None;
    }
    Some(journal.state)
}

/// Emergency route restoration for use during process exit.
///
/// Reads the globally saved TUN state and restores the original default
/// route. Uses synchronous `Command::output()` (no thread spawning) to
/// ensure commands complete even during process teardown.
pub fn emergency_restore_routes() {
    restore_routes_owned(None);
}

pub(crate) fn restore_routes_after_exit(owner: u32) {
    restore_routes_owned(Some(owner));
}

fn restore_routes_owned(owner: Option<u32>) {
    let path = route_journal_path();
    let _lock = match route_lock() {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!("Route recovery lock unavailable: {error}");
            return;
        }
    };
    if let Some(owner) = owner {
        let journal = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_yaml::from_str::<RouteJournal>(&text).ok());
        if !journal.is_some_and(|journal| journal.owner_pid == owner) {
            return;
        }
    }
    emergency_restore_routes_unlocked_for(owner);
}

fn emergency_restore_routes_unlocked() {
    emergency_restore_routes_unlocked_for(None);
}

fn emergency_restore_routes_unlocked_for(exited_owner: Option<u32>) {
    // In-memory state covers this process. A journal covers a previous
    // process that exited without restoring (crash, kill). A live owner is
    // left alone.
    let Some(state) = take_exit_state(exited_owner) else {
        return;
    };

    tracing::info!(
        "Emergency: restoring routes (gateway={}, iface={})",
        state.orig_gateway,
        state.orig_iface
    );

    #[cfg(target_os = "linux")]
    {
        if state.tun_name.is_empty() {
            // Compatibility with pre-split-route journals.
            let _ = run_cmd_sync(
                "ip",
                &["route", "del", "default", "via", &TUN_GATEWAY.to_string()],
            );
        } else {
            for prefix in LINUX_TUN_PREFIXES {
                let _ = run_cmd_sync_strs("ip", &linux_tun_route("del", prefix, &state.tun_name));
            }
        }
        for ip in &state.bypass_ips {
            let _ = run_cmd_sync(
                "ip",
                &[
                    "route",
                    "del",
                    &format!("{ip}/32"),
                    "via",
                    &state.orig_gateway.to_string(),
                    "dev",
                    &state.orig_iface,
                ],
            );
        }
    }

    #[cfg(target_os = "macos")]
    let mut restored = true;
    #[cfg(target_os = "macos")]
    {
        // Remove our temporary scoped default before restoring the physical
        // default; deleting it afterwards can remove the restored route.
        if state.scoped_default_v4 {
            let _ = run_cmd_sync_strs(
                "route",
                &macos_scoped_v4_args("delete", &state.orig_iface, &state.orig_gateway),
            );
        }
        restored &= macos_restore_default(
            &TUN_GATEWAY.to_string(),
            &state.orig_gateway.to_string(),
            false,
            |args| run_cmd_sync("route", args),
        );
        for ip in &state.bypass_ips {
            let _ = run_cmd_sync(
                "route",
                &[
                    "-n",
                    "delete",
                    "-host",
                    &ip.to_string(),
                    &state.orig_gateway.to_string(),
                ],
            );
        }
    }

    #[cfg(target_os = "windows")]
    {
        // No physical route was removed. Re-adding one here could override a
        // network change or duplicate a router advertisement.
        let _ = run_cmd_sync(
            "route",
            &[
                "delete",
                "0.0.0.0",
                "mask",
                "0.0.0.0",
                &TUN_GATEWAY.to_string(),
            ],
        );
        for ip in &state.bypass_ips {
            let _ = run_cmd_sync(
                "route",
                &[
                    "delete",
                    &ip.to_string(),
                    "mask",
                    "255.255.255.255",
                    &state.orig_gateway.to_string(),
                ],
            );
        }
    }

    // IPv6 teardown — symmetric with what setup installed.
    if let Some(v6) = &state.v6 {
        tracing::info!("Emergency: restoring IPv6 routes (iface={})", v6.orig_iface);

        #[cfg(target_os = "linux")]
        {
            let _ = run_cmd_sync_strs(
                "ip",
                &linux_v6_default_del_args(&v6.tun_gateway, &v6.tun_name),
            );
            for ip in &v6.bypass_ips {
                let _ = run_cmd_sync_strs(
                    "ip",
                    &linux_v6_bypass_args("del", ip, &v6.orig_gateway, &v6.orig_iface),
                );
            }
        }

        #[cfg(target_os = "macos")]
        {
            let gw6 = scoped_v6_gateway(&v6.orig_gateway, &v6.orig_iface);
            restored &= macos_restore_default(&v6.tun_gateway.to_string(), &gw6, true, |args| {
                run_cmd_sync("route", args)
            });

            for ip in &v6.bypass_ips {
                let _ = run_cmd_sync_strs("route", &macos_v6_bypass_args("delete", ip, &gw6));
            }
        }

        #[cfg(target_os = "windows")]
        {
            let _ = run_cmd_sync_strs("netsh", &windows_v6_del_default_args(&v6.tun_name));

            for ip in &v6.bypass_ips {
                let _ = run_cmd_sync_strs(
                    "netsh",
                    &windows_v6_bypass_del_args(ip, &v6.orig_iface, &v6.orig_gateway),
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    if !restored {
        tracing::warn!("Could not restore macOS default route; retaining recovery record");
    } else {
        clear_tun_exit_state();
    }
    #[cfg(not(target_os = "macos"))]
    clear_tun_exit_state();
    super::outbound_bind::clear_outbound_bind();
    if let Err(error) = crate::system_proxy::flush_system_dns_cache() {
        tracing::warn!("DNS cache invalidation after TUN restore failed: {error}");
    }
}

/// Run a command synchronously without spawning a thread.
/// Used during process exit when spawned threads may be killed by the OS.
fn run_cmd_sync(cmd: &str, args: &[&str]) -> Result<String> {
    let cmd_path = find_cmd(cmd).unwrap_or_else(|| cmd.to_string());
    let output = std::process::Command::new(&cmd_path)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run {} {}", cmd, args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{} {} failed: {}", cmd, args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// TUN device IP configuration.
const TUN_IPV4: Ipv4Addr = Ipv4Addr::new(10, 10, 0, 2);
const TUN_GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 10, 0, 1);
const TUN_NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);

/// TUN device IPv6 configuration.
///
/// `fd9a:4c2e:17b0::/64` is a Unique Local Address prefix (RFC 4193, inside
/// `fd00::/8`) reserved for this application. ULA space is never routed on
/// the public Internet, so the prefix cannot collide with real IPv6
/// destinations; it only needs to not clash with other ULA on the LAN,
/// which a fixed /64 in `fd9a::/16` makes vanishingly unlikely.
const TUN_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd9a, 0x4c2e, 0x17b0, 0, 0, 0, 0, 2);
const TUN_GATEWAY_V6: Ipv6Addr = Ipv6Addr::new(0xfd9a, 0x4c2e, 0x17b0, 0, 0, 0, 0, 1);
const TUN_PREFIX_V6: u8 = 64;

/// Route metric used for the TUN IPv6 default route. The original v6 default
/// route is left in place (except on macOS, where the route table only
/// tolerates one default), and this low metric makes the TUN route win.
const TUN_V6_ROUTE_METRIC: u32 = 3;
/// Metric for IPv6 bypass routes (/128 beats ::/0 on specificity anyway).
const TUN_V6_BYPASS_METRIC: u32 = 5;
/// Interface metric forced onto the TUN adapter on Windows so the effective
/// metric (interface + route) beats the physical interface's.
const TUN_V6_IFACE_METRIC: u32 = 5;

/// MSS announced to TCP peers on the TUN device. `ipstack` uses a single
/// `TcpConfig` for both address families, so the value must fit the larger
/// IPv6 header: MTU - 40 (IPv6 header) - 20 (TCP header). IPv4 peers
/// see MSS 1440 instead of 1460 at MTU 1500; slightly conservative but
/// correct for both families.
fn tun_tcp_mss(mtu: u16) -> u16 {
    mtu - 60
}

/// TUN-based transparent proxy.
///
/// Creates a TUN device, intercepts all TCP/UDP traffic via the `ipstack`
/// userspace TCP/IP stack, and forwards connections through the proxy outbound.
pub struct TunProxy {
    routing: RoutingState,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    tun_name: String,
    /// Signalled on stop so the accept loop leaves `accept()` immediately.
    shutdown: Arc<Notify>,
    /// `Some` when the TUN device was successfully assigned its IPv6 ULA
    /// address; `None` means IPv4-only mode.
    ipv6_gateway: Option<Ipv6Addr>,
    /// Completes when the accept loop exits while still marked running
    /// (device/stack failure). Intentional [`Self::stop`] clears `running`
    /// first, so this stays pending. Callers (CLI under supervisor) should
    /// exit on completion so a fresh process can rebuild TUN+DNS.
    unexpected_exit_rx: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl Drop for TunProxy {
    fn drop(&mut self) {
        // Failed route setup can drop a freshly started proxy without stop().
        // Signal the owner task to drain streams and release the device safely.
        self.running.store(false, Ordering::Relaxed);
        self.shutdown.notify_one();
    }
}

/// Information needed to set up system routes for TUN mode.
#[derive(Debug, Clone)]
pub struct TunRouteInfo {
    pub tun_name: String,
    pub tun_gateway: Ipv4Addr,
    /// IPv6 gateway of the TUN device; `None` when IPv6 setup on the device
    /// failed (IPv4-only mode).
    pub tun_gateway_v6: Option<Ipv6Addr>,
}

impl TunProxy {
    /// Start the TUN proxy.
    ///
    /// Creates a TUN device, configures `ipstack`, and spawns the accept loop.
    /// **Requires root/admin privileges.**
    ///
    /// After calling `start()`, the caller should set up system routes via
    /// [`setup_tun_routes`] to direct traffic through the TUN device.
    ///
    /// `fakeip`: when the shared fake-IP pool is attached (router
    /// transparent-proxy deployments), the TUN-intercepted DNS resolver
    /// answers international A queries from the pool and stream handlers
    /// dial the mapped DOMAIN instead of the fake address. `None` keeps
    /// the classic behavior (dial the destination IP as-is) — the right
    /// choice on desktop clients, whose own system DNS never returns fake
    /// addresses.
    ///
    /// `router`: the user's routing rule set. When attached, explicit
    /// domain rules (domain/suffix/keyword) also apply to bare-IP traffic
    /// whose originating name is known from recent DNS answers — without
    /// this, TUN traffic would only honor rules for fake-IP (proxied)
    /// destinations.
    pub fn start(
        outbound: SharedOutbound,
        fakeip: Option<Arc<FakeIpPool>>,
        router: Option<Arc<Router>>,
    ) -> Result<Self> {
        Self::start_with_stats(outbound, fakeip, router, super::ProxyStats::default())
    }

    pub fn start_with_stats(
        outbound: SharedOutbound,
        fakeip: Option<Arc<FakeIpPool>>,
        router: Option<Arc<Router>>,
        stats: super::ProxyStats,
    ) -> Result<Self> {
        // Callers with node information should use start_with_mtu_and_stats
        // after mtu::select. Without an endpoint, do not claim path discovery.
        Self::start_with_mtu_and_stats(outbound, fakeip, router, stats, mtu::FALLBACK_MTU)
    }

    /// Start with a validated selection applied to the device, stack and TCP MSS.
    pub fn start_with_mtu_and_stats(
        outbound: SharedOutbound,
        fakeip: Option<Arc<FakeIpPool>>,
        router: Option<Arc<Router>>,
        stats: super::ProxyStats,
        mtu: u16,
    ) -> Result<Self> {
        mtu::validate(mtu)?;
        validate_tun_environment()?;

        let mut tun_config = tun::Configuration::default();
        // Linux/Windows: request a fixed app-specific name so we never collide
        // with OpenVPN/etc. macOS only accepts `utunN`, and a fixed N fails when
        // that unit is already taken (common: system VPN / iCloud already hold
        // utun0–utun3). Leave the name unset so the kernel assigns a free unit.
        #[cfg(not(target_os = "macos"))]
        tun_config.tun_name(default_tun_name());
        tun_config
            .address(TUN_IPV4)
            .netmask(TUN_NETMASK)
            .destination(TUN_GATEWAY)
            .mtu(mtu)
            .up();

        #[cfg(target_os = "linux")]
        tun_config.platform_config(|p_cfg| {
            p_cfg.ensure_root_privileges(true);
        });

        let tun_dev =
            tun::create_as_async(&tun_config).with_context(tun_creation_failure_message)?;

        let tun_name = tun_dev
            .tun_name()
            .unwrap_or_else(|_| default_tun_name().to_string());

        tracing::info!(
            "TUN device created: {} ({}, MTU {}, TCP MSS {})",
            tun_name,
            TUN_IPV4,
            mtu,
            tun_tcp_mss(mtu)
        );

        // Relax reverse-path filtering on the TUN device (Linux only).
        // Strict rp_filter (common router default, inherited from
        // conf/default at device creation) drops every packet we inject
        // back into the TUN: the packet's source is a public internet IP
        // whose main-table route points out the WAN, not the TUN, so the
        // kernel discards it and clients see ERR_CONNECTION_TIMED_OUT with
        // the proxy otherwise healthy. Loose mode (2) accepts sources
        // reachable via ANY interface — exactly the reinjection case.
        relax_tun_rp_filter(&tun_name);

        // Assign the IPv6 ULA address (tun crate configures IPv4 only).
        // Non-fatal: failure leaves TUN in IPv4-only mode.
        let ipv6_gateway = configure_tun_ipv6(&tun_name);

        let mut ipstack_config = IpStackConfig::default();
        ipstack_config.mtu(mtu).expect("validated MTU");

        let mut tcp_config = TcpConfig::default();
        // Idle-session timeout: ipstack resets this timer on every read/write
        // and RSTs any connection idle longer than it. 300s was too short —
        // long-lived push/heartbeat channels (chat clients, GCM :5228,
        // Apple Push :5223, QUIC-like :4430) routinely idle for longer and
        // were killed ("session timeout reached"), making the phone app show
        // the PC as offline and delaying push delivery. 1800s is still above
        // typical push idle gaps while capping how long a dead session can
        // hold ipstack memory on a memory-tight Merlin router.
        tcp_config.timeout = std::time::Duration::from_secs(1800);
        tcp_config.options = Some(vec![TcpOptions::MaximumSegmentSize(tun_tcp_mss(mtu))]);
        // Ceiling for one LAN flow. The live cap sits on `window_limit` and
        // shrinks toward 64 KiB as more TCP sessions appear, so a speed test
        // can keep a wide download window. The receive backing budget also
        // covers reordering; ipstack bounds the window advertised to uploaders
        // separately by the capacity of its ingress and reader queues.
        let window_limit = Arc::new(AtomicU32::new(crate::resources::tun_tcp_window_bytes(1)));
        tcp_config.max_unacked_bytes = 512 * 1024;
        tcp_config.read_buffer_size = 512 * 1024;
        tcp_config.window_limit = window_limit.clone();
        tcp_config.payload_budget =
            ipstack::TcpPayloadBudget::new(crate::resources::tun_tcp_payload_budget_bytes());
        ipstack_config.with_tcp_config(tcp_config);
        ipstack_config.udp_timeout(std::time::Duration::from_secs(30));

        let budget = crate::resources::ResourceBudget::detect();
        ipstack_config.max_sessions = budget.tun_streams;
        ipstack_config.dns_session_reserve = budget.dns_queries;
        let mut ip_stack = ipstack::IpStack::new(ipstack_config, tun_dev);

        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();

        let shutdown = Arc::new(Notify::new());
        let shutdown_clone = shutdown.clone();
        let (unexpected_exit_tx, unexpected_exit_rx) = tokio::sync::oneshot::channel();

        // Cap concurrent stream tasks so a LAN scan / download burst cannot
        // grow the JoinSet (and ipstack session table) without bound.
        let max_tun_streams = budget.tun_streams;
        let max_dns_streams = budget.dns_queries;
        let active_streams = Arc::new(AtomicUsize::new(0));
        let active_dns = Arc::new(AtomicUsize::new(0));
        let active_tcp = Arc::new(AtomicUsize::new(0));

        /// Decrements the active-stream counter when a per-stream task ends.
        struct StreamSlot(Arc<AtomicUsize>, Option<Arc<AtomicUsize>>, Arc<AtomicU32>);
        impl Drop for StreamSlot {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
                if let Some(counter) = &self.1 {
                    let left = counter.fetch_sub(1, Ordering::Relaxed);
                    let now = left.saturating_sub(1).max(1);
                    self.2.store(
                        crate::resources::tun_tcp_window_bytes(now),
                        Ordering::Relaxed,
                    );
                }
            }
        }

        let routing = RoutingState::new(router);
        let stream_routing = routing.clone();
        let handle = tokio::spawn(async move {
            // Create DNS resolver for intercepting TUN DNS queries.
            //
            // Intercepted queries may originate from clients hard-coded to
            // public DNS (e.g. 8.8.8.8) — the exact queries the GFW poisons
            // over UDP. Resolve international domains via DNS-over-TLS
            // through the proxy outbound, identical to the dnsmasq → 5300
            // pipeline, so every DNS path returns clean answers.
            let mut resolver =
                DnsResolver::with_config(crate::dns::china_split_dns_config_proxy_tls());
            resolver.follow_runtime(outbound.clone());
            if let Some(pool) = &fakeip {
                resolver.set_fakeip(pool.clone());
                resolver.set_geoip(std::sync::Arc::new(crate::router::china_geoip_db()));
            }
            let dns_resolver = Arc::new(resolver);

            // Track every per-stream task so a stop can abort them instead of
            // leaving them detached. Detached tasks kept their `IpStackStream`
            // (and thus their slot in ipstack's session table) alive after the
            // accept loop exited, which both leaked memory and produced the
            // "Failed to send session removal ... channel closed" flood.
            let mut streams: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

            let mut rejected_sessions = 0u64;
            let mut health_tick = tokio::time::interval(std::time::Duration::from_secs(60));
            health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tracing::info!(
                session_limit = max_tun_streams,
                "TUN accept loop started (with DNS interception)"
            );
            while running_clone.load(Ordering::Relaxed) {
                // Race accept() against the shutdown signal.
                //
                // Without this, the loop sits in `accept()` until a packet
                // happens to arrive; a stop could only be noticed after the
                // next connection, which is what made TUN teardown feel like a
                // freeze. Selecting on the signal lets stop() return promptly
                // *without* tearing anything down early.
                let accepted = tokio::select! {
                    _ = shutdown_clone.notified() => break,
                    res = ip_stack.accept() => res,
                    // Reap finished stream tasks so the JoinSet itself does
                    // not grow unboundedly over a long TUN session.
                    Some(_) = streams.join_next(), if !streams.is_empty() => continue,
                    _ = health_tick.tick() => {
                        let (queued_packet_bytes, packet_queue_limit) = ip_stack.packet_queue_usage();
                        // ipstack TcpState order: Listen, SynReceived, Established, FinWait1,
                        // FinWait2, Closing, TimeWait, CloseWait, LastAck, Closed.
                        let (tcp_states, oldest_close_secs, receive_buffered_bytes) = ip_stack.tcp_health();
                        let tcp_events = ip_stack.tcp_event_counts();
                        let (tcp_payload_bytes, tcp_payload_limit) = ip_stack.tcp_payload_usage();
                        let process_memory = crate::resources::process_memory_kib();
                        stats.update_tun(super::TunDiagnostics {
                            sampled_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                            running:true, active:active_streams.load(Ordering::Relaxed), rejected:rejected_sessions,
                            packet_bytes:queued_packet_bytes, packet_limit:packet_queue_limit,
                            tcp_payload_bytes, tcp_payload_limit,
                            receive_buffered_bytes, tcp_states, oldest_close_secs,
                            tcp_peer_resets: tcp_events.peer_resets,
                            tcp_handshake_resets: tcp_events.handshake_resets,
                            tcp_task_errors: tcp_events.task_errors,
                            tcp_ingress_drops: tcp_events.ingress_drops,
                        });
                        tracing::info!(
                            queued_packet_bytes,
                            packet_queue_limit,
                            tcp_payload_bytes,
                            tcp_payload_limit,
                            process_rss_kib = process_memory.map(|memory| memory.0),
                            process_highwater_kib = process_memory.map(|memory| memory.1),
                            tcp_states = ?tcp_states,
                            oldest_close_secs,
                            tcp_receive_buffered_bytes = receive_buffered_bytes,
                            tcp_peer_resets = tcp_events.peer_resets,
                            tcp_handshake_resets = tcp_events.handshake_resets,
                            tcp_task_errors = tcp_events.task_errors,
                            tcp_ingress_drops = tcp_events.ingress_drops,
                            active_sessions = active_streams.load(Ordering::Relaxed),
                            active_tcp = active_tcp.load(Ordering::Relaxed),
                            active_dns = active_dns.load(Ordering::Relaxed),
                            session_limit = max_tun_streams,
                            rejected_sessions,
                            "TUN session health"
                        );
                        continue;
                    },
                };
                match accepted {
                    Ok(stream) => {
                        // DNS must remain available when data connections fill
                        // their budget; otherwise clients cannot recover even
                        // after an existing connection releases a data slot.
                        let is_dns = tun_dns_session(&stream);
                        let (active, limit) = if is_dns {
                            (active_dns.clone(), max_dns_streams)
                        } else {
                            (active_streams.clone(), max_tun_streams)
                        };
                        if active.load(Ordering::Relaxed) >= limit {
                            // Drop the stream by letting it fall out of scope:
                            // ipstack closes/RSTs; prefer this over unbounded
                            // memory growth under a connection flood.
                            rejected_sessions = rejected_sessions.saturating_add(1);
                            if rejected_sessions.is_power_of_two() {
                                tracing::warn!(
                                    session_limit = limit,
                                    active_sessions = active.load(Ordering::Relaxed),
                                    dns = is_dns,
                                    rejected_sessions,
                                    "TUN session capacity exhausted; new connection rejected"
                                );
                            }
                            continue;
                        }
                        // Route policy and node come from the same published object.
                        let (outbound, router) = match outbound.0.runtime_snapshot() {
                            Some(snapshot) => {
                                let router = snapshot.0.routing_policy();
                                (snapshot, router)
                            }
                            None => (outbound.clone(), stream_routing.snapshot()),
                        };
                        let resolver = dns_resolver.clone();
                        let fakeip = fakeip.clone();
                        let tcp_counter = if matches!(&stream, IpStackStream::Tcp(_)) {
                            let now = active_tcp.fetch_add(1, Ordering::Relaxed) + 1;
                            window_limit.store(
                                crate::resources::tun_tcp_window_bytes(now),
                                Ordering::Relaxed,
                            );
                            Some(active_tcp.clone())
                        } else {
                            None
                        };
                        active.fetch_add(1, Ordering::Relaxed);
                        let stats = stats.clone();
                        let flow_window = window_limit.clone();
                        let pressure = (active_streams.clone(), max_tun_streams);
                        streams.spawn(async move {
                            let _slot = StreamSlot(active, tcp_counter, flow_window);
                            if let Err(e) = crate::traffic::with_traffic_scope(handle_tun_stream(
                                stream, outbound, resolver, fakeip, router, stats, pressure,
                            ))
                            .await
                            {
                                tracing::debug!("TUN stream error: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        if running_clone.load(Ordering::Relaxed) {
                            tracing::warn!("TUN accept error: {}", e);
                        }
                        break;
                    }
                }
            }

            // The loop is done: cancel every in-flight stream and wait for the
            // cancellations to land before returning. The caller (stop / Drop)
            // tears the TUN device down right after this task finishes, so no
            // stream may still be holding an ipstack session at that point.
            streams.abort_all();
            while streams.join_next().await.is_some() {}
            stats.stop_tun();

            if running_clone.load(Ordering::Relaxed) {
                // Still marked running ⇒ stop()/Drop did not initiate this.
                // Transparent proxy is dead while SOCKS/DNS may still look
                // alive — tell the supervisor-facing CLI to exit so a fresh
                // process rebuilds the stack instead of sitting half-dead.
                tracing::error!(
                    "TUN accept loop exited unexpectedly — signalling fatal for supervised restart"
                );
                let _ = unexpected_exit_tx.send(());
            } else {
                tracing::info!("TUN accept loop exited");
            }
        });

        Ok(TunProxy {
            routing,
            running,
            handle: Some(handle),
            tun_name,
            shutdown,
            ipv6_gateway,
            unexpected_exit_rx: Some(unexpected_exit_rx),
        })
    }

    /// Take the oneshot that fires when the accept loop dies unexpectedly.
    ///
    /// Intended for the Merlin CLI: await this alongside Ctrl+C/SIGTERM and
    /// exit the process so `sockrocket.sh`'s supervisor can respawn.
    pub fn take_unexpected_exit(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.unexpected_exit_rx.take()
    }

    /// Publish rules for new streams without rebuilding the interface.
    pub fn replace_router(&self, router: Option<Arc<Router>>) {
        self.routing.replace(router);
    }

    /// Get the TUN device name.
    pub fn tun_name(&self) -> &str {
        &self.tun_name
    }

    /// Get route info for setting up system routes.
    pub fn route_info(&self) -> TunRouteInfo {
        TunRouteInfo {
            tun_name: self.tun_name.clone(),
            tun_gateway: TUN_GATEWAY,
            tun_gateway_v6: self.ipv6_gateway,
        }
    }

    /// Stop the TUN proxy and clean up.
    ///
    /// Signals the accept loop and **waits for it to finish** before returning.
    /// The wait must be unconditional: this function owns the TUN device through
    /// the spawned task, so returning early would let the caller destroy the
    /// adapter while `ipstack` is still using it — which is what caused the
    /// "channel closed" errors and the abort-on-panic crash seen when a stop()
    /// timeout was tried here.
    ///
    /// It is safe to wait because the loop now races `accept()` against the
    /// shutdown signal, so it returns immediately instead of blocking until the
    /// next packet.
    pub async fn stop(mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.shutdown.notify_one();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
        tracing::info!("TUN proxy stopped");
    }
}

fn tun_dns_session(stream: &IpStackStream) -> bool {
    match stream {
        IpStackStream::Tcp(tcp) => tcp.peer_addr().port() == 53,
        IpStackStream::Udp(udp) => udp.peer_addr().port() == 53,
        _ => false,
    }
}

/// Handle a single TUN stream (TCP, UDP, or ICMP).
async fn handle_tun_stream(
    stream: IpStackStream,
    outbound: SharedOutbound,
    dns_resolver: Arc<DnsResolver>,
    fakeip: Option<Arc<FakeIpPool>>,
    router: Option<Arc<Router>>,
    stats: super::ProxyStats,
    pressure: (Arc<AtomicUsize>, usize),
) -> Result<()> {
    // DNS upstreams are selected by resolver policy. Handle both transports
    // before installing the intercepted connection's client/destination scope.
    if tun_dns_session(&stream) {
        return match stream {
            IpStackStream::Tcp(tcp) => crate::dns::serve_tcp_dns_client(tcp, &dns_resolver).await,
            IpStackStream::Udp(mut udp) => handle_tun_dns(&mut udp, &dns_resolver).await,
            _ => unreachable!("only TCP and UDP can be DNS sessions"),
        };
    }
    let source = match &stream {
        IpStackStream::Tcp(tcp) => Some(tcp.local_addr().ip()),
        IpStackStream::Udp(udp) => Some(udp.local_addr().ip()),
        _ => None,
    };
    let destination = match &stream {
        IpStackStream::Tcp(tcp) => Some(tcp.peer_addr().ip()),
        IpStackStream::Udp(udp) => Some(udp.peer_addr().ip()),
        _ => None,
    };
    let names = TunDnsTarget {
        pool: fakeip.as_deref(),
        domestic: destination.and_then(|ip| fakeip.as_ref()?.lookup_domestic(ip)),
    };
    let real_destination = destination.filter(|ip| crate::dns::fakeip::fake_ipv4(*ip).is_none());
    super::routing::with_client_source(
        source,
        super::routing::with_tun_destination(
            real_destination,
            names.domestic.is_some(),
            super::routing::with_tun_family(
                destination,
                handle_tun_stream_inner(stream, outbound, names, router, stats, pressure),
            ),
        ),
    )
    .await
}

async fn handle_tun_stream_inner(
    stream: IpStackStream,
    outbound: SharedOutbound,
    names: TunDnsTarget<'_>,
    router: Option<Arc<Router>>,
    stats: super::ProxyStats,
    pressure: (Arc<AtomicUsize>, usize),
) -> Result<()> {
    match stream {
        IpStackStream::Tcp(mut tcp) => {
            let dst = tcp.peer_addr();
            // Fake-IP restore: the address is a pool token, not a routable
            // destination. Dial the mapped DOMAIN so the relay resolves it
            // server-side — the same path SOCKS5 clients use, and the only
            // one an unlock-model exit can actually complete.
            let port = dst.port();
            let host = match names.dial_host(dst.ip(), router.as_deref()) {
                Ok(host) => host,
                Err(e) => {
                    tracing::debug!("TUN TCP {}: {}", dst, e);
                    let _ = tcp.shutdown().await;
                    return Ok(());
                }
            };
            let (host, prefix) = tun_tls_target(
                &mut tcp,
                &host,
                port,
                names.domestic.is_some(),
                router.as_ref(),
            )
            .await?;
            let mut tcp = super::tls_sniff::Replay::new(tcp, prefix);
            tracing::debug!("TUN TCP: -> {host}:{port}");

            let connection = stats.track_active(format!("{}:{}", host, port), "TUN TCP");
            match connect_upstream(&outbound, &host, port).await {
                Ok(mut remote) => {
                    let result = relay_with_pressure(
                        &mut connection.observe(&mut tcp),
                        &mut remote,
                        std::time::Duration::from_secs(1800),
                        Some(pressure),
                    )
                    .await;
                    // The relay completes graceful half-closes itself. On an
                    // error, drop both ends instead of waiting for a second
                    // remote shutdown that may never complete after a reset.
                    match result {
                        Ok((up, down)) => connection.finish(up, down),
                        Err(e) => tracing::debug!("TUN TCP relay error {}:{}: {}", host, port, e),
                    }
                }
                Err(e) => {
                    tracing::debug!("TUN TCP connect failed {}:{}: {}", host, port, e);
                    let _ = tcp.shutdown().await;
                }
            }
        }
        IpStackStream::Udp(mut udp) => {
            let dst = udp.peer_addr();

            let port = dst.port();
            let host = match names.dial_host(dst.ip(), router.as_deref()) {
                Ok(host) => host,
                Err(e) => {
                    tracing::debug!("TUN UDP {}: {}", dst, e);
                    let _ = udp.shutdown().await;
                    return Ok(());
                }
            };
            tracing::debug!("TUN UDP: -> {host}:{port}");

            let remote = match tokio::time::timeout(
                super::connector::UPSTREAM_CONNECT_TIMEOUT,
                outbound.0.connect_datagram(&host, port),
            )
            .await
            {
                Ok(Ok(remote)) => remote,
                Ok(Err(error)) => {
                    // QUIC treats silence as "keep waiting". A refusal, a
                    // connect error, or a missing datagram transport must
                    // answer with port unreachable so the client falls back
                    // to TCP instead of stalling the page.
                    if let Err(send_error) = udp.reject_port_unreachable() {
                        tracing::debug!("TUN UDP port unreachable {}: {}", dst, send_error);
                    }
                    tracing::debug!("TUN UDP {}: {}", dst, error);
                    let _ = udp.shutdown().await;
                    return Ok(());
                }
                Err(_) => {
                    // The same blackhole as a refusal: the association budget
                    // is already 10s, and dropping the flow without ICMP makes
                    // HTTP/3 wait that out on every new site.
                    if let Err(send_error) = udp.reject_port_unreachable() {
                        tracing::debug!("TUN UDP port unreachable {}: {}", dst, send_error);
                    }
                    tracing::debug!("TUN UDP {}: association timed out", dst);
                    let _ = udp.shutdown().await;
                    return Ok(());
                }
            };
            let connection = stats.track_active(format!("{}:{}", host, port), "TUN UDP");
            let result = super::datagram::relay_tun(&mut udp, &connection, remote.as_ref()).await;
            let _ = udp.shutdown().await;
            result?;
            connection.finish(0, 0);
        }
        IpStackStream::UnknownTransport(pkt) => {
            if pkt.src_addr().is_ipv4()
                && pkt.ip_protocol() == IpNumber::ICMP
                && let Ok((icmp_header, req_payload)) = Icmpv4Header::from_slice(pkt.payload())
                && let etherparse::Icmpv4Type::EchoRequest(echo) = icmp_header.icmp_type
            {
                let mut resp = Icmpv4Header::new(etherparse::Icmpv4Type::EchoReply(echo));
                resp.update_checksum(req_payload);
                let mut payload = resp.to_bytes().to_vec();
                payload.extend_from_slice(req_payload);
                let _ = pkt.send(payload);
            } else if pkt.src_addr().is_ipv6()
                && pkt.ip_protocol() == IpNumber::IPV6_ICMP
                && let (IpAddr::V6(src), IpAddr::V6(dst)) = (pkt.src_addr(), pkt.dst_addr())
            {
                // Only ICMPv6 echo requests are answered. NDP (RS/RA/NS/NA)
                // and every other ICMPv6 control message is deliberately
                // dropped here — it must never be proxied upstream.
                if let Some(reply) = icmpv6_echo_reply(pkt.payload(), dst, src) {
                    let _ = pkt.send(reply);
                }
            }
        }
        IpStackStream::UnknownNetwork(_) => {}
    }
    Ok(())
}

/// Handle DNS queries intercepted from TUN.
///
/// Applications commonly reuse a UDP association for multiple queries
/// (e.g. A followed by AAAA), so keep answering until the association
/// closes instead of shutting the stream down after a single query.
/// Each query is resolved with the built-in DnsResolver (bypassing the
/// tunnel) and answered with a synthesized DNS response.
async fn handle_tun_dns(udp: &mut ipstack::IpStackUdpStream, resolver: &DnsResolver) -> Result<()> {
    use std::future::poll_fn;
    while let Some(query) = poll_fn(|cx| udp.poll_recv_datagram(cx)).await? {
        if query.len() < 12 {
            continue;
        }
        let response = crate::dns::answer_raw_dns_query(resolver, &query).await;
        let response =
            crate::dns::wire::udp_response_for_mtu(&query, response, udp.max_payload_len());
        poll_fn(|cx| udp.poll_send_datagram(cx, &response)).await?;
    }
    Ok(())
}

/// Convert a SocketAddr to (host_string, port).
#[cfg(test)]
fn addr_to_host_port(addr: &SocketAddr) -> (String, u16) {
    (addr.ip().to_string(), addr.port())
}

/// Snapshot the DNS attribution once for both the routing hint and the dial target.
struct TunDnsTarget<'a> {
    pool: Option<&'a FakeIpPool>,
    domestic: Option<String>,
}

impl TunDnsTarget<'_> {
    fn dial_host(&self, ip: IpAddr, router: Option<&Router>) -> Result<String> {
        if let Some(pool) = self.pool
            && let Some(token) = crate::dns::fakeip::fake_ipv4(ip)
        {
            return pool
                .lookup(token)
                .with_context(|| format!("fake-IP {ip} has no live mapping"));
        }
        if let Some(name) = &self.domestic
            && router.is_none_or(|r| {
                r.route_domestic_hints
                    || r.has_client_rules()
                    || r.route_domain_only(name).is_some()
            })
        {
            return Ok(name.clone());
        }
        // Keep the client's actual CDN endpoint where a domain is unnecessary.
        // The full routing policy still evaluates IP, port and source rules first.
        Ok(ip.to_string())
    }
}

/// Recover only an explicit domain policy for an otherwise anonymous TLS flow.
/// Keep the original destination context so higher-priority IP/source rules
/// still participate in the normal ordered route evaluation.
pub(super) async fn tun_tls_target<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    host: &str,
    port: u16,
    known_domestic: bool,
    router: Option<&Arc<Router>>,
) -> Result<(String, Vec<u8>)> {
    if !known_domestic
        && port == 443
        && host.parse::<IpAddr>().is_ok()
        && let Some(router) = router
    {
        let (name, prefix) = super::tls_sniff::read_name(stream).await?;
        if let Some(name) = name
            && router.route_domain_only(&name).is_some()
        {
            return Ok((name, prefix));
        }
        return Ok((host.to_owned(), prefix));
    }
    Ok((host.to_owned(), Vec::new()))
}

/// Build an ICMPv6 echo reply for a received packet payload, or `None` when
/// the payload is not an echo request (NDP and other control traffic).
///
/// `reply_src`/`reply_dst` are the addresses of the *reply* packet (i.e. the
/// request's dst/src) — the ICMPv6 checksum covers the IPv6 pseudo-header, so
/// it must be computed over the swapped pair.
fn icmpv6_echo_reply(payload: &[u8], reply_src: Ipv6Addr, reply_dst: Ipv6Addr) -> Option<Vec<u8>> {
    let (icmp_header, req_payload) = Icmpv6Header::from_slice(payload).ok()?;
    let etherparse::Icmpv6Type::EchoRequest(echo) = icmp_header.icmp_type else {
        return None;
    };
    let mut resp = Icmpv6Header::new(etherparse::Icmpv6Type::EchoReply(echo));
    resp.update_checksum(reply_src.octets(), reply_dst.octets(), req_payload)
        .ok()?;
    let mut out = resp.to_bytes().to_vec();
    out.extend_from_slice(req_payload);
    Some(out)
}

// ─── Platform default TUN device name ───

fn default_tun_name() -> &'static str {
    // Fallback label when the driver does not report a name. On Linux/Windows
    // we also request this exact name at create time. On macOS the create path
    // leaves the name unset (kernel picks a free `utunN`); this string is only
    // used if `tun_name()` somehow fails after a successful create.
    #[cfg(target_os = "macos")]
    {
        "utun"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "sockrocket-tun"
    }
}

// ─── Cross-platform route setup ───

/// DNS server IPs that must bypass TUN to avoid a DNS resolution loop.
/// When TUN intercepts port-53 UDP and resolves via these servers,
/// the outbound DNS packets must NOT re-enter the TUN device.
const DNS_BYPASS_IPS: &[Ipv4Addr] = &[
    Ipv4Addr::new(8, 8, 8, 8),
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(223, 5, 5, 5),
    Ipv4Addr::new(119, 29, 29, 29),
];

/// IPv6 DNS servers that must bypass TUN, mirroring [`DNS_BYPASS_IPS`]:
/// Google, Cloudflare, AliDNS, DNSPod.
const DNS_BYPASS_IPS_V6: &[Ipv6Addr] = &[
    Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
    Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
    Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1),
    Ipv6Addr::new(0x2402, 0x4e00, 0, 0, 0, 0, 0, 0),
];

/// A failed add may mean the host already had this route. Never record it
/// as ours: both normal and crash cleanup must leave it alone.
fn extend_owned_routes<A: Copy + Eq + std::hash::Hash + std::fmt::Display>(
    owned: &mut Vec<A>,
    requested: &[A],
    mut add: impl FnMut(&A) -> Result<String>,
) {
    let mut seen = owned
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    for ip in requested {
        if seen.insert(*ip) {
            match add(ip) {
                Ok(_) => owned.push(*ip),
                Err(error) => tracing::debug!("Bypass route for {ip} not added: {error}"),
            }
        }
    }
}

fn add_bypass_route(ip: &Ipv4Addr, gateway: &Ipv4Addr, iface: &str) -> Result<String> {
    #[cfg(target_os = "windows")]
    {
        let _ = iface;
        run_cmd(
            "route",
            &[
                "add",
                &ip.to_string(),
                "mask",
                "255.255.255.255",
                &gateway.to_string(),
                "metric",
                "5",
            ],
        )
    }
    #[cfg(target_os = "linux")]
    {
        run_cmd(
            "ip",
            &[
                "route",
                "add",
                &format!("{ip}/32"),
                "via",
                &gateway.to_string(),
                "dev",
                iface,
            ],
        )
    }
    #[cfg(target_os = "macos")]
    {
        let _ = iface;
        run_cmd(
            "route",
            &["-n", "add", "-host", &ip.to_string(), &gateway.to_string()],
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (ip, gateway, iface);
        bail!("TUN routes are configured by the platform")
    }
}

// ─── IPv6 device configuration and bypass routes ───

/// Set the TUN device's `rp_filter` to loose mode (2) on Linux.
///
/// Writes `/proc/sys/net/ipv4/conf/<dev>/rp_filter` directly instead of
/// shelling out to `sysctl`: minimal busybox builds (e.g. AsusWRT-Merlin
/// routers) ship without a `sysctl` applet, and a silent failure there
/// leaves strict filtering in place, which blackholes the whole LAN.
/// Retries briefly because the interface's conf entry may lag device
/// creation by a few milliseconds on slow embedded kernels.
fn relax_tun_rp_filter(tun_name: &str) {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/sys/net/ipv4/conf/{}/rp_filter", tun_name);
        let mut last_err = None;
        for attempt in 0..10 {
            match std::fs::write(&path, "2") {
                Ok(()) => {
                    if attempt > 0 {
                        tracing::info!(
                            "TUN {}: rp_filter relaxed to loose (2) on attempt {}",
                            tun_name,
                            attempt + 1
                        );
                    } else {
                        tracing::debug!("TUN {}: rp_filter relaxed to loose (2)", tun_name);
                    }
                    return;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        tracing::warn!(
            "TUN {}: failed to relax rp_filter ({:?}); strict reverse-path \
             filtering will drop transparent-proxy replies",
            tun_name,
            last_err
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = tun_name;
}

/// What to do with this TUN device's own `disable_ipv6` sysctl.
///
/// A new interface copies `default.disable_ipv6`. That inherited 1 is not a
/// decision about the proxy; IPv6 on other interfaces and forwarding stay
/// untouched. Missing sysctl means this kernel has no IPv6 for the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(target_os = "linux", test))]
enum TunIpv6Enable {
    AlreadyOn,
    TurnOn,
    Missing,
}

#[cfg(any(target_os = "linux", test))]
fn tun_ipv6_enable_action(current: Option<&str>) -> TunIpv6Enable {
    match current.map(str::trim) {
        None => TunIpv6Enable::Missing,
        Some("0") => TunIpv6Enable::AlreadyOn,
        Some(_) => TunIpv6Enable::TurnOn,
    }
}

/// Enable IPv6 on this TUN device only, then assign its ULA.
///
/// The `tun` crate (0.8) only configures IPv4, so the v6 address is applied
/// with platform tools after device creation. Failure is **non-fatal**: the
/// caller falls back to IPv4-only mode (`None`).
fn configure_tun_ipv6(tun_name: &str) -> Option<Ipv6Addr> {
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = tun_name;
        return None;
    }

    #[cfg(target_os = "linux")]
    let result = enable_linux_tun_ipv6(tun_name)
        .and_then(|_| run_cmd_strs("ip", &linux_v6_addr_args(tun_name)));

    #[cfg(target_os = "macos")]
    let result = run_cmd_strs("ifconfig", &macos_v6_addr_args(tun_name));

    #[cfg(target_os = "windows")]
    let result = {
        // The WinTun adapter may take a moment to become configurable.
        let args = windows_v6_addr_args(tun_name);
        let mut last_err = None;
        let mut ok = false;
        for attempt in 0..3 {
            match run_cmd_strs("netsh", &args) {
                Ok(_) => {
                    ok = true;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        }
        if ok {
            Ok(String::new())
        } else {
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("netsh failed")))
        }
    };

    match result {
        Ok(_) => {
            tracing::info!(
                "TUN device {} IPv6 address: {}/{}",
                tun_name,
                TUN_IPV6,
                TUN_PREFIX_V6
            );
            Some(TUN_GATEWAY_V6)
        }
        Err(e) => {
            tracing::warn!(
                "IPv6 address setup on TUN device {} failed: {:#}. Continuing in IPv4-only mode.",
                tun_name,
                e
            );
            None
        }
    }
}

/// Add one IPv6 loop-avoidance route for `ip` (platform-specific).
#[cfg(target_os = "windows")]
fn add_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) -> Result<String> {
    run_cmd_strs("netsh", &windows_v6_bypass_add_args(ip, iface, gateway))
}

/// Remove one IPv6 loop-avoidance route (platform-specific).
#[cfg(target_os = "windows")]
fn remove_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) {
    let _ = run_cmd_strs("netsh", &windows_v6_bypass_del_args(ip, iface, gateway));
}

#[cfg(target_os = "linux")]
fn add_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) -> Result<String> {
    run_cmd_strs("ip", &linux_v6_bypass_args("add", ip, gateway, iface))
}

#[cfg(target_os = "linux")]
fn remove_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) {
    let _ = run_cmd_strs("ip", &linux_v6_bypass_args("del", ip, gateway, iface));
}

#[cfg(target_os = "macos")]
fn add_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) -> Result<String> {
    run_cmd_strs(
        "route",
        &macos_v6_bypass_args("add", ip, &scoped_v6_gateway(gateway, iface)),
    )
}

#[cfg(target_os = "macos")]
fn remove_bypass_route_v6(ip: &Ipv6Addr, gateway: &Ipv6Addr, iface: &str) {
    let _ = run_cmd_strs(
        "route",
        &macos_v6_bypass_args("delete", ip, &scoped_v6_gateway(gateway, iface)),
    );
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn add_bypass_route_v6(_ip: &Ipv6Addr, _gateway: &Ipv6Addr, _iface: &str) -> Result<String> {
    bail!("TUN routes are configured by the platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn remove_bypass_route_v6(_ip: &Ipv6Addr, _gateway: &Ipv6Addr, _iface: &str) {}

/// Replace the loop-avoidance routes while TUN is still running.
///
/// TUN sends everything to the virtual adapter, so the proxy server's own IP
/// must be exempted or our outbound connection to it would loop straight back
/// into TUN. That exempt set is built when TUN starts — which means it only
/// ever covered *the node selected at that moment*. Switching nodes swapped the
/// outbound but left the old exemptions in place, so the new node's IP was not
/// exempt: its traffic went into TUN, looped, and the node appeared
/// unreachable. Call this on every node change to keep the exemptions in sync.
pub fn update_tun_bypass_ips(proxy_server_ips: &[IpAddr]) -> Result<()> {
    let _lock = route_lock()?;
    let mut state = tun_exit_state()
        .lock()
        .map_err(|_| anyhow::anyhow!("TUN exit state lock poisoned"))?
        .clone()
        .context("TUN is not running — no bypass routes to update")?;
    // Keep existing exemptions for live connections and group members.
    let (v4, v6) = split_by_family(proxy_server_ips);
    let old_v4_count = state.bypass_ips.len();
    let old_v6_count = state.v6.as_ref().map_or(0, |s| s.bypass_ips.len());
    let over_budget = |count: usize| count > 4096;
    anyhow::ensure!(
        !over_budget(
            state
                .bypass_ips
                .iter()
                .chain(&v4)
                .collect::<std::collections::HashSet<_>>()
                .len()
        ) && !state.v6.as_ref().is_some_and(|s| over_budget(
            s.bypass_ips
                .iter()
                .chain(&v6)
                .collect::<std::collections::HashSet<_>>()
                .len()
        )),
        "TUN bypass route budget exceeded; restart TUN to reset"
    );
    extend_owned_routes(&mut state.bypass_ips, &v4, |ip| {
        add_bypass_route(ip, &state.orig_gateway, &state.orig_iface)
    });
    if let Some(s) = state.v6.as_mut() {
        extend_owned_routes(&mut s.bypass_ips, &v6, |ip| {
            add_bypass_route_v6(ip, &s.orig_gateway, &s.orig_iface)
        });
    }
    if state.bypass_ips.len() != old_v4_count
        || state.v6.as_ref().map_or(0, |s| s.bypass_ips.len()) != old_v6_count
    {
        save_tun_exit_state(&state)?;
    }
    Ok(())
}

/// Set up system routes to direct all traffic through the TUN device.
///
/// IPv4 routes are installed with /32 bypass routes for the proxy and DNS. IPv6 is **best-effort**: when the TUN device got
/// its v6 address and the host has an IPv6 default gateway, a v6 default
/// route via TUN plus /128 bypass routes are installed; any failure in the v6
/// path is logged and skipped so IPv4-only TUN keeps working.
///
/// Returns a [`TunRouteGuard`] that restores routes on drop.
pub fn setup_tun_routes(
    route_info: &TunRouteInfo,
    proxy_server_ips: &[IpAddr],
) -> Result<TunRouteGuard> {
    let _lock = route_lock()?;
    anyhow::ensure!(
        tun_exit_state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none(),
        "TUN routes are already active"
    );
    if let Some(path) = route_journal_path() {
        anyhow::ensure!(
            !path.try_exists()?,
            "Existing TUN routes must be restored before starting another session"
        );
    }

    // Combine proxy server IPs and DNS server IPs for loop avoidance.
    let (mut bypass_ips, mut bypass_ips_v6) = split_by_family(proxy_server_ips);
    for &ip in DNS_BYPASS_IPS {
        if !bypass_ips.contains(&ip) {
            bypass_ips.push(ip);
        }
    }
    for &ip in DNS_BYPASS_IPS_V6 {
        if !bypass_ips_v6.contains(&ip) {
            bypass_ips_v6.push(ip);
        }
    }

    let (orig_gateway, orig_iface) =
        get_default_gateway().context("Failed to get default gateway")?;

    tracing::info!(
        "Original default route: {} via {}",
        orig_gateway,
        orig_iface
    );

    // Bind sockrocket's own outbound sockets to the physical interface so that
    // direct-routed connections don't follow the TUN default route straight
    // back into the TUN (infinite session loop). Must be active before the
    // routes below are changed.
    anyhow::ensure!(
        orig_gateway != TUN_GATEWAY
            && !orig_iface.starts_with("utun")
            && !orig_iface.starts_with("sockrocket-tun"),
        "Another TUN already owns the default route; stop that VPN before enabling Sockrocket TUN"
    );
    static SESSION: AtomicUsize = AtomicUsize::new(1);
    let mut state = TunExitState {
        session: SESSION.fetch_add(1, Ordering::Relaxed),
        tun_name: route_info.tun_name.clone(),
        scoped_default_v4: false,
        orig_gateway,
        orig_iface,
        bypass_ips: Vec::new(),
        v6: None,
    };
    // Do not change system routes if we cannot create the recovery record.
    if let Err(error) =
        save_tun_exit_state(&state).and_then(|_| install_outbound_bind(&state.orig_iface))
    {
        clear_tun_exit_state();
        return Err(error);
    }
    let setup = (|| -> Result<()> {
        extend_owned_routes(&mut state.bypass_ips, &bypass_ips, |ip| {
            add_bypass_route(ip, &state.orig_gateway, &state.orig_iface)
        });
        save_tun_exit_state(&state)?;
        #[cfg(target_os = "linux")]
        setup_routes_linux(route_info)?;
        #[cfg(target_os = "macos")]
        setup_routes_macos(route_info, &mut state)?;
        #[cfg(target_os = "windows")]
        setup_routes_windows(route_info)?;
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        bail!("Platform TUN routing unsupported");

        tracing::info!("IPv4 routes set to TUN device {}", route_info.tun_name);
        setup_tun_routes_v6(route_info, &bypass_ips_v6, &mut state)
    })();
    if let Err(error) = setup {
        emergency_restore_routes_unlocked();
        return Err(error);
    }
    Ok(TunRouteGuard {
        session: state.session,
        restored: AtomicBool::new(false),
    })
}

/// Activate outbound-socket binding to the physical interface for the
/// duration of TUN mode (see the `outbound_bind` module docs for why).
fn install_outbound_bind(orig_iface: &str) -> Result<()> {
    #[cfg(windows)]
    {
        // On Windows the "interface" learned from `route print` is the
        // adapter's local IPv4 address, so resolve the index by address.
        let index = orig_iface
            .parse::<Ipv4Addr>()
            .ok()
            .and_then(super::outbound_bind::interface_index_by_ip);
        match index {
            Some(idx) => {
                tracing::info!("Binding outbound sockets to interface index {}", idx);
                super::outbound_bind::set_outbound_bind(super::outbound_bind::OutboundBind {
                    if_index_v4: Some(idx),
                    // apply() falls back to the v4 index for v6 sockets.
                    if_index_v6: None,
                    if_name: None,
                });
            }
            None => {
                bail!("Cannot bind outbound sockets to physical interface {orig_iface}");
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        super::outbound_bind::set_outbound_bind(super::outbound_bind::OutboundBind {
            if_index_v4: None,
            if_index_v6: None,
            if_name: Some(orig_iface.to_string()),
        });
    }
    #[cfg(target_os = "macos")]
    {
        match super::outbound_bind::interface_index_by_name(orig_iface) {
            Some(idx) => {
                super::outbound_bind::set_outbound_bind(super::outbound_bind::OutboundBind {
                    if_index_v4: Some(idx),
                    if_index_v6: Some(idx),
                    if_name: Some(orig_iface.to_owned()),
                });
            }
            None => {
                bail!("Cannot bind outbound sockets to physical interface {orig_iface}");
            }
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = orig_iface;
    Ok(())
}

/// Set up IPv6 routes through the TUN device on a best-effort basis.
///
/// Record the gateway before changing it. A failed route command only
/// disables IPv6. A failed recovery record must abort setup.
fn setup_tun_routes_v6(
    route_info: &TunRouteInfo,
    bypass_ips_v6: &[Ipv6Addr],
    state: &mut TunExitState,
) -> Result<()> {
    let tun_gateway_v6 = match route_info.tun_gateway_v6 {
        Some(gw) => gw,
        None => {
            tracing::info!("TUN device has no IPv6 address; skipping IPv6 route setup");
            return Ok(());
        }
    };

    let (orig_gateway_v6, orig_iface_v6) = match get_default_gateway_v6() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "No IPv6 default gateway detected ({}); TUN continues in IPv4-only mode",
                e
            );
            return Ok(());
        }
    };

    tracing::info!(
        "Original IPv6 default route: {} via {}",
        orig_gateway_v6,
        orig_iface_v6
    );

    let mut v6 = TunV6ExitState {
        orig_gateway: orig_gateway_v6,
        orig_iface: orig_iface_v6,
        tun_gateway: tun_gateway_v6,
        tun_name: route_info.tun_name.clone(),
        bypass_ips: Vec::new(),
    };
    extend_owned_routes(&mut v6.bypass_ips, bypass_ips_v6, |ip| {
        add_bypass_route_v6(ip, &v6.orig_gateway, &v6.orig_iface)
    });
    state.v6 = Some(v6.clone());
    save_tun_exit_state(state)?;

    #[cfg(target_os = "linux")]
    let result = setup_routes_linux_v6(route_info, &tun_gateway_v6);
    #[cfg(target_os = "macos")]
    let result = setup_routes_macos_v6(&tun_gateway_v6);
    #[cfg(target_os = "windows")]
    let result = setup_routes_windows_v6(route_info, &tun_gateway_v6);
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let result: Result<()> = Ok(());

    if let Err(error) = result {
        tracing::warn!("IPv6 route setup failed: {error:#}. TUN continues in IPv4-only mode");
        for ip in &v6.bypass_ips {
            remove_bypass_route_v6(ip, &v6.orig_gateway, &v6.orig_iface);
        }
        state.v6 = None;
        save_tun_exit_state(state)?;
    } else {
        tracing::info!(
            "IPv6 default route set to TUN device {}",
            route_info.tun_name
        );
    }
    Ok(())
}

/// Guard that restores system routes when dropped. Only store the session
/// identity: node switches can add bypass routes after the guard was created.
pub struct TunRouteGuard {
    session: usize,
    restored: AtomicBool,
}

impl TunRouteGuard {
    /// Explicitly restore routes.
    pub fn restore(&self) {
        if self.restored.load(Ordering::Acquire) {
            return;
        }
        let _lock = match route_lock() {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!("Route cleanup lock unavailable: {error}");
                return;
            }
        };
        if self.restored.swap(true, Ordering::AcqRel) {
            return;
        }
        let current = tun_exit_state()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|state| state.session == self.session);
        if current {
            emergency_restore_routes_unlocked();
        }
    }
}

impl Drop for TunRouteGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

// ─── Linux implementation ───

// Physical routes must remain usable by SO_BINDTODEVICE sockets. A second
// default with metric 10 loses to common metric-0 DHCP defaults. Two /1s
// win on prefix length without deleting or modifying the original route.
// This is local desktop traffic. It does not require system-wide forwarding.
#[cfg(any(target_os = "linux", test))]
const LINUX_TUN_PREFIXES: [&str; 2] = ["0.0.0.0/1", "128.0.0.0/1"];

#[cfg(any(target_os = "linux", test))]
fn linux_tun_route(action: &str, prefix: &str, tun_name: &str) -> Vec<String> {
    vec![
        "route".into(),
        action.into(),
        prefix.into(),
        "via".into(),
        TUN_GATEWAY.to_string(),
        "dev".into(),
        tun_name.into(),
        "metric".into(),
        "10".into(),
    ]
}

#[cfg(target_os = "linux")]
fn setup_routes_linux(route_info: &TunRouteInfo) -> Result<()> {
    wait_for_tun_device(&route_info.tun_name)?;
    for prefix in LINUX_TUN_PREFIXES {
        run_cmd_strs("ip", &linux_tun_route("add", prefix, &route_info.tun_name)).with_context(
            || {
                format!(
                    "Failed to set {prefix} through TUN device {}. {}",
                    route_info.tun_name,
                    tun_route_failure_hint()
                )
            },
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn setup_routes_linux_v6(route_info: &TunRouteInfo, tun_gateway_v6: &Ipv6Addr) -> Result<()> {
    run_cmd_strs(
        "ip",
        &linux_v6_default_add_args(tun_gateway_v6, &route_info.tun_name),
    )
    .with_context(|| {
        format!(
            "Failed to set IPv6 default route through TUN device {}. {}",
            route_info.tun_name,
            tun_route_failure_hint()
        )
    })?;

    Ok(())
}

// ─── macOS implementation ───

#[cfg(any(target_os = "macos", test))]
fn macos_scoped_v4_args(action: &str, iface: &str, gateway: &Ipv4Addr) -> Vec<String> {
    vec![
        "-n".into(),
        action.into(),
        "-ifscope".into(),
        iface.into(),
        "default".into(),
        gateway.to_string(),
    ]
}

#[cfg(any(target_os = "macos", test))]
fn has_macos_scoped_default(output: &str, iface: &str) -> bool {
    let interface_matches = output.lines().any(|line| {
        line.trim()
            .strip_prefix("interface:")
            .is_some_and(|value| value.trim() == iface)
    });
    let scoped = output.lines().any(|line| {
        line.trim().strip_prefix("flags:").is_some_and(|flags| {
            flags
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|flag| flag == "IFSCOPE")
        })
    });
    interface_matches && scoped
}

#[cfg(target_os = "macos")]
fn setup_routes_macos(route_info: &TunRouteInfo, state: &mut TunExitState) -> Result<()> {
    let orig_iface = &state.orig_iface;
    let orig_gateway = &state.orig_gateway;

    // IP_BOUND_IF sockets need an interface-scoped default after the global
    // default moves to utun. Without it connect() fails with ENETUNREACH.
    let scoped = run_cmd("route", &["-n", "get", "-ifscope", orig_iface, "default"]);
    // route get -ifscope can fall back to the unscoped physical default
    // before TUN starts. That fallback vanishes when the global route moves
    // to utun, so only an actual IFSCOPE route protects bound direct sockets.
    let already_present = scoped
        .as_ref()
        .is_ok_and(|output| has_macos_scoped_default(output, orig_iface));
    if !already_present {
        run_cmd_strs(
            "route",
            &macos_scoped_v4_args("add", orig_iface, orig_gateway),
        )?;
        state.scoped_default_v4 = true;
        save_tun_exit_state(state)?;
    }

    // Never delete a working default when change fails. A missing route
    // can be added, otherwise leave the original untouched.
    let tun_gw = route_info.tun_gateway.to_string();
    run_cmd("route", &["-n", "change", "default", &tun_gw])
        .or_else(|_| run_cmd("route", &["-n", "add", "default", &tun_gw]))
        .with_context(|| {
            format!(
                "Failed to set default route through TUN. {}",
                tun_route_failure_hint()
            )
        })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn setup_routes_macos_v6(tun_gateway_v6: &Ipv6Addr) -> Result<()> {
    let tun_gw = tun_gateway_v6.to_string();
    run_cmd_strs("route", &macos_v6_change_default_args(&tun_gw))
        .or_else(|_| run_cmd_strs("route", &macos_v6_add_default_args(&tun_gw)))
        .context("Failed to set IPv6 default route through TUN")?;
    Ok(())
}

/// Avoid overwriting a newer physical or VPN default after a network
/// change. When the utun was already removed, add only if no route exists.
#[cfg(any(target_os = "macos", test))]
fn macos_restore_default(
    tun_gateway: &str,
    original: &str,
    ipv6: bool,
    mut route: impl FnMut(&[&str]) -> Result<String>,
) -> bool {
    let family = if ipv6 { "-inet6" } else { "-inet" };
    if let Ok(current) = route(&["-n", "get", family, "default"]) {
        let gateway = current
            .lines()
            .find_map(|line| line.trim().strip_prefix("gateway:").map(str::trim));
        if gateway != Some(tun_gateway) {
            return true;
        }
        if route(&["-n", "change", family, "default", original]).is_ok() {
            return true;
        }
    }
    route(&["-n", "add", family, "default", original]).is_ok()
}

// ─── Windows implementation ───

#[cfg(target_os = "windows")]
fn setup_routes_windows(route_info: &TunRouteInfo) -> Result<()> {
    let tun_gw = route_info.tun_gateway.to_string();
    // Apply a low adapter metric only for the lifetime of this adapter.
    run_cmd(
        "netsh",
        &[
            "interface",
            "ipv4",
            "set",
            "interface",
            &format!("interface={}", route_info.tun_name),
            "metric=5",
            "store=active",
        ],
    )?;

    // Add the TUN default route *alongside* the original one with a lower
    // metric. The original must stay: outbound sockets bound to the physical
    // interface (IP_UNICAST_IF, see outbound_bind) need a default route that
    // egresses that interface, or every bound connect fails instantly with
    // "no route to host". Unbound traffic still picks the TUN route (metric 3
    // beats the original's, typically 25-30).
    // Delete any stale TUN default first so re-runs are idempotent.
    let _ = run_cmd("route", &["delete", "0.0.0.0", "mask", "0.0.0.0", &tun_gw]);
    run_cmd(
        "route",
        &["add", "0.0.0.0", "mask", "0.0.0.0", &tun_gw, "metric", "3"],
    )
    .with_context(|| {
        format!(
            "Failed to set default route through TUN. {}",
            tun_route_failure_hint()
        )
    })?;

    Ok(())
}

#[cfg(target_os = "windows")]
fn setup_routes_windows_v6(route_info: &TunRouteInfo, tun_gateway_v6: &Ipv6Addr) -> Result<()> {
    // Effective route metric = interface metric + route metric. Force the
    // TUN interface metric low so the added default wins over the physical
    // interface's (typically automatic, i.e. high) metric.
    run_cmd_strs(
        "netsh",
        &windows_v6_set_iface_metric_args(&route_info.tun_name),
    )?;

    run_cmd_strs(
        "netsh",
        &windows_v6_add_default_args(
            &route_info.tun_name,
            tun_gateway_v6,
            Some(TUN_V6_ROUTE_METRIC),
        ),
    )
    .with_context(|| {
        format!(
            "Failed to set IPv6 default route through TUN. {}",
            tun_route_failure_hint()
        )
    })?;

    Ok(())
}

// ─── Cross-platform default gateway detection ───

fn get_default_gateway() -> Result<(Ipv4Addr, String)> {
    #[cfg(target_os = "linux")]
    {
        get_default_gateway_linux()
    }
    #[cfg(target_os = "macos")]
    {
        get_default_gateway_macos()
    }
    #[cfg(target_os = "windows")]
    {
        get_default_gateway_windows()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        bail!("TUN mode is not supported on this platform")
    }
}

#[cfg(target_os = "linux")]
fn get_default_gateway_linux() -> Result<(Ipv4Addr, String)> {
    if let Ok(content) = std::fs::read_to_string("/proc/net/route")
        && let Some(route) = gateway::linux_proc(&content)
    {
        return Ok(route);
    }
    let output = run_cmd("ip", &["route", "show", "default"])?;
    gateway::linux_ip(&output).context("No default gateway found on Linux")
}

#[cfg(target_os = "macos")]
fn get_default_gateway_macos() -> Result<(Ipv4Addr, String)> {
    // Use `route -n get default` to obtain the gateway and interface
    let output = run_cmd("route", &["-n", "get", "default"])?;
    let mut gateway: Option<Ipv4Addr> = None;
    let mut iface: Option<String> = None;

    for line in output.lines() {
        let line = line.trim();
        if let Some(gw) = line.strip_prefix("gateway:") {
            gateway = gw.trim().parse().ok();
        }
        if let Some(if_name) = line.strip_prefix("interface:") {
            iface = Some(if_name.trim().to_string());
        }
    }

    match (gateway, iface) {
        (Some(gw), Some(ifc)) => Ok((gw, ifc)),
        (Some(gw), None) => Ok((gw, "en0".to_string())),
        _ => {
            // Fallback: parse `netstat -rn`
            let ns_output = run_cmd("netstat", &["-rn"])?;
            for line in ns_output.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 4
                    && fields[0] == "default"
                    && let Ok(gw) = fields[1].parse::<Ipv4Addr>()
                {
                    let if_name = fields.last().unwrap_or(&"en0");
                    return Ok((gw, if_name.to_string()));
                }
            }
            bail!("No default gateway found on macOS")
        }
    }
}

#[cfg(target_os = "windows")]
fn get_default_gateway_windows() -> Result<(Ipv4Addr, String)> {
    if let Ok(output) = run_cmd("route", &["print", "-4", "0.0.0.0"])
        && let Some(route) = gateway::windows_v4(&output)
    {
        return Ok(route);
    }
    // Keep the fallback locale-independent and include the real local IPv4
    // address. A synthetic 0.0.0.0 cannot be bound to a physical interface.
    let output = run_cmd(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"Get-NetRoute -DestinationPrefix '0.0.0.0/0' -PolicyStore ActiveStore |
               Where-Object { $_.NextHop -ne '0.0.0.0' } | ForEach-Object {
                 $ip = Get-NetIPAddress -AddressFamily IPv4 -InterfaceIndex $_.InterfaceIndex -AddressState Preferred |
                   Where-Object { !$_.SkipAsSource } | Select-Object -First 1 -ExpandProperty IPAddress
                 if ($ip) { "0.0.0.0 0.0.0.0 $($_.NextHop) $ip $($_.RouteMetric + $_.InterfaceMetric)" }
               }"#,
        ],
    )?;
    gateway::windows_v4(&output).context("No default gateway found on Windows")
}

// ─── Cross-platform IPv6 default gateway detection ───
//
// Best-effort: callers treat an error as "host has no IPv6 connectivity" and
// keep TUN in IPv4-only mode.

fn get_default_gateway_v6() -> Result<(Ipv6Addr, String)> {
    #[cfg(target_os = "linux")]
    {
        get_default_gateway_v6_linux()
    }
    #[cfg(target_os = "macos")]
    {
        get_default_gateway_v6_macos()
    }
    #[cfg(target_os = "windows")]
    {
        get_default_gateway_v6_windows()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        bail!("IPv6 TUN mode is not supported on this platform")
    }
}

#[cfg(target_os = "linux")]
fn get_default_gateway_v6_linux() -> Result<(Ipv6Addr, String)> {
    // Example line: "default via fe80::1 dev eth0 proto ra metric 1024"
    let output = run_cmd("ip", &["-6", "route", "show", "default"])?;
    gateway::linux_ip::<Ipv6Addr>(&output).context("No IPv6 default gateway found on Linux")
}

#[cfg(target_os = "macos")]
fn get_default_gateway_v6_macos() -> Result<(Ipv6Addr, String)> {
    // `route -n get -inet6 default` prints "gateway:" and "interface:" lines.
    let output = run_cmd("route", &["-n", "get", "-inet6", "default"])?;
    parse_macos_v6_route_get(&output).context("No IPv6 default gateway found on macOS")
}

#[cfg(target_os = "windows")]
fn get_default_gateway_v6_windows() -> Result<(Ipv6Addr, String)> {
    // Numeric indexes avoid lossy aliases in localized Windows code pages.
    let output = run_cmd(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"Get-NetRoute -DestinationPrefix '::/0' -PolicyStore ActiveStore |
               Where-Object { $_.NextHop -ne '::' } |
               Sort-Object { $_.RouteMetric + $_.InterfaceMetric } |
               Select-Object -First 1 | ForEach-Object { "$($_.NextHop)|$($_.InterfaceIndex)" }"#,
        ],
    )?;

    parse_windows_ps_v6_gateway(&output).context("No IPv6 default gateway found on Windows")
}

// ─── TUN device readiness check ───

/// Wait for a TUN device to appear and be operational.
#[cfg(target_os = "linux")]
fn wait_for_tun_device(tun_name: &str) -> Result<()> {
    let sys_path = format!("/sys/class/net/{}", tun_name);
    let operstate_path = format!("{}/operstate", sys_path);

    for i in 0..20 {
        if std::path::Path::new(&sys_path).exists() {
            // Check if device is up (operstate is "up" or "unknown" for TUN)
            if let Ok(state) = std::fs::read_to_string(&operstate_path) {
                let state = state.trim();
                if state == "up" || state == "unknown" {
                    tracing::debug!(
                        "TUN device {} ready (state: {}, attempt {})",
                        tun_name,
                        state,
                        i
                    );
                    return Ok(());
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // If the device exists but operstate never became up, still try
    if std::path::Path::new(&sys_path).exists() {
        tracing::warn!(
            "TUN device {} exists but may not be fully ready, proceeding anyway",
            tun_name
        );
        return Ok(());
    }

    bail!("TUN device {} did not appear within 2 seconds", tun_name)
}

// ─── Utility functions ───

/// Run an external command with a timeout and return its output.
fn run_cmd(cmd: &str, args: &[&str]) -> Result<String> {
    run_cmd_timeout(cmd, args, std::time::Duration::from_secs(10))
}

/// Run an external command with a specific timeout.
fn run_cmd_timeout(cmd: &str, args: &[&str], timeout: std::time::Duration) -> Result<String> {
    let cmd_path = find_cmd(cmd).unwrap_or_else(|| cmd.to_string());
    let cmd_path_clone = cmd_path.clone();
    let args_owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let args_display = args.join(" ");

    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let result = std::process::Command::new(&cmd_path_clone)
            .args(&args_owned)
            .output();
        let _ = tx.send(result);
    });

    match rx.recv_timeout(timeout) {
        Ok(Ok(output)) => {
            let _ = handle.join();
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("{} {} failed: {}", cmd, args_display, stderr.trim());
            }
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            bail!("Failed to run {} {}: {}", cmd, args_display, e);
        }
        Err(_) => {
            // Timeout - the thread may still be running but we proceed
            bail!(
                "{} {} timed out after {}s",
                cmd,
                args_display,
                timeout.as_secs()
            );
        }
    }
}

/// Find a command in PATH or common system directories.
fn find_cmd(cmd: &str) -> Option<String> {
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(output) = std::process::Command::new("which").arg(cmd).output()
            && output.status.success()
        {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Some(path);
            }
        }
        for dir in &["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
            let path = format!("{}/{}", dir, cmd);
            if std::path::Path::new(&path).exists() {
                return Some(path);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(output) = std::process::Command::new("where").arg(cmd).output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if !path.is_empty() {
                    return Some(path);
                }
            }
        }
    }
    None
}

// ─── Pure helpers: command builders and output parsers ───
//
// Everything in this section is platform-independent pure code so it can be
// unit-tested without root on any host. The cfg-gated platform code above
// only picks which builder's output to feed to `run_cmd*`.
//
// Builders for platforms other than the compilation target are intentionally
// kept (dead code on this target) so the tests exercise them everywhere.

/// Run a command with args built by the string builders below.
fn run_cmd_strs(cmd: &str, args: &[String]) -> Result<String> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cmd(cmd, &arg_refs)
}

/// Synchronous variant for the emergency restore path.
fn run_cmd_sync_strs(cmd: &str, args: &[String]) -> Result<String> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cmd_sync(cmd, &arg_refs)
}

/// Split mixed IP addresses by family (order preserved).
fn split_by_family(ips: &[IpAddr]) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for ip in ips {
        match ip {
            IpAddr::V4(a) => v4.push(*a),
            IpAddr::V6(a) => v6.push(*a),
        }
    }
    (v4, v6)
}

/// Format a v6 gateway for macOS `route`: link-local gateways need a
/// `%iface` scope or the kernel cannot resolve the next hop.
#[allow(dead_code)] // used on macOS only; tested everywhere
fn scoped_v6_gateway(gateway: &Ipv6Addr, iface: &str) -> String {
    if gateway.is_unicast_link_local() {
        format!("{}%{}", gateway, iface)
    } else {
        gateway.to_string()
    }
}

// — Linux (`ip -6`) —

#[allow(dead_code)]
fn linux_v6_addr_args(dev: &str) -> Vec<String> {
    vec![
        "-6".into(),
        "addr".into(),
        "replace".into(),
        format!("{}/{}", TUN_IPV6, TUN_PREFIX_V6),
        "dev".into(),
        dev.into(),
    ]
}

/// Turn IPv6 on for the proxy TUN device. Does not change `all`, `default`,
/// or forwarding, so firmware WAN advertisements stay as they were.
#[cfg(target_os = "linux")]
fn enable_linux_tun_ipv6(tun_name: &str) -> Result<()> {
    let path = format!("/proc/sys/net/ipv6/conf/{tun_name}/disable_ipv6");
    let mut last_err = None;
    for attempt in 0..10 {
        let action = match std::fs::read_to_string(&path) {
            Ok(value) => tun_ipv6_enable_action(Some(&value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tun_ipv6_enable_action(None)
            }
            Err(error) => {
                last_err = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        match action {
            TunIpv6Enable::AlreadyOn => return Ok(()),
            TunIpv6Enable::Missing => {
                bail!("TUN {tun_name}: IPv6 sysctl is not available");
            }
            TunIpv6Enable::TurnOn => match std::fs::write(&path, "0") {
                Ok(()) => {
                    tracing::info!("TUN {tun_name}: IPv6 enabled on the proxy interface");
                    return Ok(());
                }
                Err(error) => last_err = Some(error),
            },
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    bail!("TUN {tun_name}: failed to enable IPv6 ({last_err:?})")
}

#[allow(dead_code)]
fn linux_v6_default_add_args(tun_gw: &Ipv6Addr, dev: &str) -> Vec<String> {
    vec![
        "-6".into(),
        "route".into(),
        "add".into(),
        "default".into(),
        "via".into(),
        tun_gw.to_string(),
        "dev".into(),
        dev.into(),
        "metric".into(),
        TUN_V6_ROUTE_METRIC.to_string(),
    ]
}

#[allow(dead_code)]
fn linux_v6_default_del_args(tun_gw: &Ipv6Addr, dev: &str) -> Vec<String> {
    vec![
        "-6".into(),
        "route".into(),
        "del".into(),
        "default".into(),
        "via".into(),
        tun_gw.to_string(),
        "dev".into(),
        dev.into(),
    ]
}

#[allow(dead_code)]
fn linux_v6_bypass_args(action: &str, ip: &Ipv6Addr, gw: &Ipv6Addr, dev: &str) -> Vec<String> {
    vec![
        "-6".into(),
        "route".into(),
        action.into(),
        format!("{}/128", ip),
        "via".into(),
        gw.to_string(),
        "dev".into(),
        dev.into(),
    ]
}

// — macOS (`ifconfig` / `route -inet6`) —

#[allow(dead_code)]
fn macos_v6_addr_args(dev: &str) -> Vec<String> {
    vec![
        dev.into(),
        "inet6".into(),
        TUN_IPV6.to_string(),
        "prefixlen".into(),
        TUN_PREFIX_V6.to_string(),
    ]
}

#[allow(dead_code)]
fn macos_v6_change_default_args(scoped_gw: &str) -> Vec<String> {
    vec![
        "-n".into(),
        "change".into(),
        "-inet6".into(),
        "default".into(),
        scoped_gw.into(),
    ]
}

#[allow(dead_code)]
fn macos_v6_add_default_args(scoped_gw: &str) -> Vec<String> {
    vec![
        "-n".into(),
        "add".into(),
        "-inet6".into(),
        "default".into(),
        scoped_gw.into(),
    ]
}

#[allow(dead_code)]
fn macos_v6_bypass_args(action: &str, ip: &Ipv6Addr, scoped_gw: &str) -> Vec<String> {
    vec![
        "-n".into(),
        action.into(),
        "-inet6".into(),
        "-host".into(),
        ip.to_string(),
        scoped_gw.into(),
    ]
}

// — Windows (`netsh interface ipv6`) —

#[allow(dead_code)]
fn windows_v6_addr_args(iface: &str) -> Vec<String> {
    vec![
        "interface".into(),
        "ipv6".into(),
        "set".into(),
        "address".into(),
        format!("interface={}", iface),
        format!("address={}/{}", TUN_IPV6, TUN_PREFIX_V6),
    ]
}

#[allow(dead_code)]
fn windows_v6_set_iface_metric_args(iface: &str) -> Vec<String> {
    vec![
        "interface".into(),
        "ipv6".into(),
        "set".into(),
        "interface".into(),
        format!("interface={}", iface),
        format!("metric={}", TUN_V6_IFACE_METRIC),
        "store=active".into(),
    ]
}

#[allow(dead_code)]
fn windows_v6_add_default_args(iface: &str, gw: &Ipv6Addr, metric: Option<u32>) -> Vec<String> {
    let mut args = vec![
        "interface".into(),
        "ipv6".into(),
        "add".into(),
        "route".into(),
        "prefix=::/0".into(),
        format!("interface={}", iface),
        format!("nexthop={}", gw),
    ];
    if let Some(m) = metric {
        args.push(format!("metric={}", m));
    }
    args.push("store=active".into());
    args
}

#[allow(dead_code)]
fn windows_v6_del_default_args(iface: &str) -> Vec<String> {
    vec![
        "interface".into(),
        "ipv6".into(),
        "delete".into(),
        "route".into(),
        "prefix=::/0".into(),
        format!("interface={}", iface),
    ]
}

#[allow(dead_code)]
fn windows_v6_bypass_add_args(ip: &Ipv6Addr, iface: &str, gw: &Ipv6Addr) -> Vec<String> {
    vec![
        "interface".into(),
        "ipv6".into(),
        "add".into(),
        "route".into(),
        format!("prefix={}/128", ip),
        format!("interface={}", iface),
        format!("nexthop={}", gw),
        format!("metric={}", TUN_V6_BYPASS_METRIC),
        "store=active".into(),
    ]
}

#[allow(dead_code)]
fn windows_v6_bypass_del_args(ip: &Ipv6Addr, iface: &str, gateway: &Ipv6Addr) -> Vec<String> {
    vec![
        "interface".into(),
        "ipv6".into(),
        "delete".into(),
        "route".into(),
        format!("prefix={}/128", ip),
        format!("interface={}", iface),
        format!("nexthop={gateway}"),
        "store=active".into(),
    ]
}

// — output parsers —

/// Parse `route -n get -inet6 default` output ("gateway:" / "interface:"
/// lines). The gateway may carry a `%iface` scope suffix.
#[allow(dead_code)] // used on macOS only; tested everywhere
fn parse_macos_v6_route_get(output: &str) -> Option<(Ipv6Addr, String)> {
    let mut gateway: Option<Ipv6Addr> = None;
    let mut iface: Option<String> = None;

    for line in output.lines() {
        let line = line.trim();
        if let Some(gw) = line.strip_prefix("gateway:") {
            let token = gw.trim();
            let bare = token.split('%').next().unwrap_or(token);
            gateway = bare.parse::<Ipv6Addr>().ok();
        }
        if let Some(if_name) = line.strip_prefix("interface:") {
            iface = Some(if_name.trim().to_string());
        }
    }

    match (gateway, iface) {
        (Some(gw), Some(ifc)) if !gw.is_unspecified() && !ifc.is_empty() => Some((gw, ifc)),
        _ => None,
    }
}

/// Parse PowerShell `Get-NetRoute ::/0` output as "<NextHop>|<interface index or alias>".
#[allow(dead_code)] // used on Windows only; tested everywhere
fn parse_windows_ps_v6_gateway(output: &str) -> Option<(Ipv6Addr, String)> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (gw, iface) = line.split_once('|')?;
    let gw: Ipv6Addr = gw.trim().split('%').next()?.parse().ok()?;
    if gw.is_unspecified() {
        return None;
    }
    let iface = iface.trim();
    if iface.is_empty() {
        return None;
    }
    Some((gw, iface.to_string()))
}

/// Resolve a hostname to all IP addresses (IPv4 and IPv6) for route setup.
///
/// This is the TUN-bypass resolver: bypass routes are installed per family,
/// so an AAAA-only node yields v6 addresses here and TUN startup must not be
/// refused just because no A record exists.
pub fn resolve_to_ips(host: &str) -> Vec<IpAddr> {
    use std::net::ToSocketAddrs;
    // Bare IPv6 literals are ambiguous in a formatted host:port string.
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    (host, 0)
        .to_socket_addrs()
        .unwrap_or_else(|_| vec![].into_iter())
        .map(|addr| addr.ip())
        .collect()
}

/// Resolve a hostname to IPv4 addresses for route setup.
pub fn resolve_to_ipv4(host: &str) -> Vec<Ipv4Addr> {
    resolve_to_ips(host)
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(v4),
            _ => None,
        })
        .collect()
}

/// Check if TUN mode is supported on the current platform.
pub fn tun_supported() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    ))
}

/// Return a human-readable description of TUN requirements for the current OS.
pub fn tun_requirements() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "Requires root or CAP_NET_ADMIN capability"
    }
    #[cfg(target_os = "macos")]
    {
        "Requires administrator privileges (macOS will prompt to restart elevated)"
    }
    #[cfg(target_os = "windows")]
    {
        "Requires Administrator privileges"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        "TUN mode is not supported on this platform"
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivilegeStatus {
    Privileged,
    Missing,
    Unknown,
}

fn validate_tun_environment() -> Result<()> {
    if !tun_supported() {
        bail!("{}", tun_requirements());
    }

    #[cfg(target_os = "linux")]
    {
        if !std::path::Path::new("/dev/net/tun").exists() {
            bail!(
                "TUN device node /dev/net/tun is missing. Load the tun kernel module and ensure the device node exists."
            );
        }

        // Check that required routing commands are available.
        let mut missing = Vec::new();
        if find_cmd("ip").is_none() {
            missing.push("ip (install: apt install iproute2 / dnf install iproute)");
        }
        if !missing.is_empty() {
            bail!(
                "TUN mode requires the following commands: {}",
                missing.join(", ")
            );
        }
    }

    #[cfg(target_os = "windows")]
    {
        if find_cmd("route").is_none() {
            bail!(
                "TUN mode requires the 'route' command (should be available by default on Windows)"
            );
        }
    }

    match current_privilege_status() {
        PrivilegeStatus::Missing if cfg!(any(target_os = "macos", target_os = "windows")) => {
            bail!("{}", tun_requirements());
        }
        _ => Ok(()),
    }
}

fn tun_creation_failure_message() -> String {
    #[cfg(target_os = "linux")]
    if !std::path::Path::new("/dev/net/tun").exists() {
        return "Failed to create TUN device: /dev/net/tun is missing. Load the tun kernel module and ensure the device node exists.".to_string();
    }

    match current_privilege_status() {
        PrivilegeStatus::Missing => format!("Failed to create TUN device. {}", tun_requirements()),
        PrivilegeStatus::Privileged => {
            #[cfg(target_os = "windows")]
            {
                "Failed to create TUN device even though the process has Administrator privileges\n\
                 (the underlying OS error is preserved in this error chain). The bundled WinTun\n\
                 driver may have failed to load, or a stale adapter from a previous run may\n\
                 be conflicting — check the log for details."
                    .to_string()
            }
            #[cfg(not(target_os = "windows"))]
            {
                "Failed to create TUN device. The TUN driver or adapter may be unavailable on this system.".to_string()
            }
        }
        PrivilegeStatus::Unknown => format!(
            "Failed to create TUN device. Ensure the TUN driver is installed and {}",
            tun_requirements().to_lowercase()
        ),
    }
}

fn tun_route_failure_hint() -> String {
    match current_privilege_status() {
        PrivilegeStatus::Missing => tun_requirements().to_string(),
        PrivilegeStatus::Privileged => {
            #[cfg(target_os = "macos")]
            {
                "Elevated process could not create a utun interface (name conflict or utun control unavailable).".to_string()
            }
            #[cfg(not(target_os = "macos"))]
            {
                "The current process already has elevated privileges, so the TUN interface or routing command likely failed to initialize correctly.".to_string()
            }
        }
        PrivilegeStatus::Unknown => format!(
            "Ensure the required routing tools are available and {}",
            tun_requirements().to_lowercase()
        ),
    }
}

fn current_privilege_status() -> PrivilegeStatus {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if unix_is_root() {
            return PrivilegeStatus::Privileged;
        }
        PrivilegeStatus::Missing
    }

    #[cfg(target_os = "windows")]
    {
        return match windows_is_elevated() {
            Some(true) => PrivilegeStatus::Privileged,
            Some(false) => PrivilegeStatus::Missing,
            None => PrivilegeStatus::Unknown,
        };
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        PrivilegeStatus::Unknown
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe extern "C" {
    fn geteuid() -> u32;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_is_root() -> bool {
    unsafe { geteuid() == 0 }
}

#[cfg(target_os = "windows")]
fn windows_is_elevated() -> Option<bool> {
    // Use Win32 API — most reliable way to check admin privileges
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn IsUserAnAdmin() -> i32;
    }
    Some(unsafe { IsUserAnAdmin() != 0 })
}

/// Whether the current process holds the privileges TUN mode needs.
/// On Windows this is "running as Administrator"; on Unix, root.
pub fn tun_privileged() -> bool {
    matches!(current_privilege_status(), PrivilegeStatus::Privileged)
}

/// Escape a path/arg for a POSIX shell single-quoted string.
#[cfg(target_os = "macos")]
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escape a string for an AppleScript double-quoted literal.
#[cfg(target_os = "macos")]
fn applescript_double_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Ignore the authorization prompt and its shell, even if they include all
/// arguments in their command line. Only this launcher's root GUI counts.
#[cfg(target_os = "macos")]
fn elevated_gui_running(expected: &str) -> bool {
    std::process::Command::new("/bin/ps")
        .args(["-axww", "-o", "uid=,command="])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && elevated_gui_in_listing(&String::from_utf8_lossy(&output.stdout), expected)
        })
}

#[cfg(any(target_os = "macos", test))]
fn elevated_gui_in_listing(listing: &str, expected: &str) -> bool {
    listing.lines().any(|line| {
        line.trim_start()
            .split_once(char::is_whitespace)
            .is_some_and(|(uid, command)| uid == "0" && command.trim() == expected)
    })
}

#[test]
fn elevation_waits_for_the_requested_root_gui() {
    let expected = "/My Apps/Sockrocket --tun-admin --tun-admin-pending --tun-launcher=123";
    let waiting = format!(
        " 501 /usr/bin/osascript -e {expected}\n 0 /bin/sh -c {expected}\n 501 {expected}\n 0 {expected}4"
    );
    assert!(!elevated_gui_in_listing(&waiting, expected));
    assert!(elevated_gui_in_listing(
        &format!("{waiting}\n  0  {expected}\n"),
        expected
    ));
}

/// Relaunch the current executable as root via macOS Authorization
/// (`osascript` → `do shell script … with administrator privileges`).
/// Passes `--tun-admin` plus any extra args (typically `--tun-admin-pending`).
/// On approval the elevated process starts; the caller should exit.
///
/// The GUI is left in the foreground of the admin shell (no `nohup`/`&`):
/// under `do shell script`, `nohup` fails with "can't detach from console"
/// and a background job is often reaped when that shell exits — which looked
/// like a crash after the password dialog. We return as soon as the elevated
/// process appears (or when osascript fails / the user cancels).
#[cfg(target_os = "macos")]
pub fn relaunch_elevated(extra_args: &[&str]) -> Result<()> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    // Keep the interactive user's HOME so the root GUI still finds config /
    // WindowServer-friendly paths instead of /var/root.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/var/root".into());
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());

    let launcher = format!("--tun-launcher={}", std::process::id());
    let mut argv = vec![exe.to_string_lossy().into_owned(), "--tun-admin".to_owned()];
    argv.extend(extra_args.iter().map(|arg| arg.to_string()));
    argv.push(launcher);
    let expected = argv.join(" ");
    let command = argv
        .iter()
        .map(|s| shell_single_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    // Never redirect privileged output into a shared, predictable temporary file.
    let shell_cmd = format!(
        "HOME={} USER={} exec {command} >/dev/null 2>&1",
        shell_single_quote(&home),
        shell_single_quote(&user)
    );
    let script = format!(
        "do shell script {} with administrator privileges",
        applescript_double_quote(&shell_cmd)
    );

    let mut child = Command::new("/usr/bin/osascript")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to run osascript: {e}"))?;

    {
        use std::io::Write;
        let mut input = child.stdin.take().context("Missing osascript input")?;
        writeln!(input, "{script}")?;
    }
    // Password dialog can take a while; elevated process must appear before
    // we declare success. osascript stays alive for the life of the GUI.
    for _ in 0..450 {
        if elevated_gui_running(&expected) {
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    use std::io::Read;
                    let _ = err.read_to_string(&mut stderr);
                }
                if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("user canceled")
                {
                    anyhow::bail!("Administrator approval cancelled by user");
                }
                anyhow::bail!(
                    "macOS elevation failed (osascript {}): {}",
                    status,
                    stderr.trim().replace('\n', " ")
                );
            }
            Ok(None) => {}
            Err(e) => anyhow::bail!("Failed to wait for osascript: {e}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!("Timed out waiting for administrator approval");
}

/// Relaunch elevated and immediately exit the current (unprivileged) process.
#[cfg(target_os = "macos")]
pub fn relaunch_elevated_and_exit(extra_args: &[&str]) -> ! {
    match relaunch_elevated(extra_args) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("macOS elevation failed: {e:#}");
            std::process::exit(1);
        }
    }
}

/// Relaunch the current executable with Administrator privileges via the UAC
/// prompt (`ShellExecuteW "runas"`), passing `--tun-admin` plus any extra args.
/// The UAC consent dialog is shown by the OS; on user approval the new
/// elevated process starts and this one should exit (see
/// [`relaunch_elevated_and_exit`]). Returns `Err` when the user cancels the
/// prompt or the relaunch fails.
#[cfg(target_os = "windows")]
pub fn relaunch_elevated(extra_args: &[&str]) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    let exe = std::env::current_exe()?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut params: Vec<u16> = Vec::new();
    for (i, arg) in std::iter::once("--tun-admin")
        .chain(extra_args.iter().copied())
        .enumerate()
    {
        if i > 0 {
            params.push(b' ' as u16);
        }
        params.extend(arg.encode_utf16());
    }
    params.push(0);

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> *mut core::ffi::c_void;
    }
    const SW_SHOWNORMAL: i32 = 1;

    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns > 32 on success; ≤ 32 is an error code.
    // 1223 = ERROR_CANCELLED (user dismissed the UAC prompt).
    let code = result as usize;
    if code > 32 {
        Ok(())
    } else if code == 1223 {
        anyhow::bail!("UAC elevation cancelled by user")
    } else {
        anyhow::bail!("ShellExecuteW runas failed with code {}", code)
    }
}

/// Relaunch elevated and immediately exit the current (unprivileged) process.
/// The elevated child carries `--tun-admin` so the new instance knows to
/// auto-start TUN mode once it is up.
#[cfg(target_os = "windows")]
pub fn relaunch_elevated_and_exit(extra_args: &[&str]) -> ! {
    match relaunch_elevated(extra_args) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("UAC elevation failed: {e:#}");
            std::process::exit(1);
        }
    }
}

// === WinTun DLL auto-install (Windows only) ===

#[allow(dead_code)]
const WINTUN_DLL: &str = "wintun.dll";

// Embed the architecture-specific wintun.dll at compile time.
// The DLL files are from https://www.wintun.net/builds/wintun-0.14.1.zip
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const WINTUN_DLL_BYTES: &[u8] = include_bytes!("../../resources/wintun/wintun_amd64.dll");

#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
const WINTUN_DLL_BYTES: &[u8] = include_bytes!("../../resources/wintun/wintun_arm64.dll");

#[cfg(all(target_os = "windows", target_arch = "x86"))]
const WINTUN_DLL_BYTES: &[u8] = include_bytes!("../../resources/wintun/wintun_x86.dll");

/// Check if wintun.dll is available (exists next to the executable or in PATH).
pub fn wintun_dll_available() -> bool {
    #[cfg(not(target_os = "windows"))]
    {
        true // not needed on non-Windows
    }
    #[cfg(target_os = "windows")]
    {
        wintun_dll_path().map(|p| p.exists()).unwrap_or(false)
    }
}

/// Path where wintun.dll should be placed (next to the executable).
#[allow(dead_code)]
fn wintun_dll_path() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.join(WINTUN_DLL)))
}

/// Ensure wintun.dll is available. Extracts the embedded DLL if missing, and
/// replaces it if the existing file does not match the bundled driver (wrong
/// architecture, stale or corrupted copy left by a previous version).
#[cfg(target_os = "windows")]
pub async fn ensure_wintun_dll() -> Result<std::path::PathBuf> {
    let dll_path = wintun_dll_path()
        .ok_or_else(|| anyhow::anyhow!("cannot determine executable directory"))?;

    if dll_path.exists() {
        match std::fs::read(&dll_path) {
            Ok(existing) if existing == WINTUN_DLL_BYTES => {
                tracing::info!(
                    "wintun.dll found at {} (matches bundled driver)",
                    dll_path.display()
                );
                return Ok(dll_path);
            }
            Ok(existing) => {
                tracing::warn!(
                    "wintun.dll at {} differs from the bundled driver ({} vs {} bytes), replacing it",
                    dll_path.display(),
                    existing.len(),
                    WINTUN_DLL_BYTES.len()
                );
            }
            Err(e) => {
                tracing::warn!(
                    "cannot read existing wintun.dll at {} ({}), re-extracting",
                    dll_path.display(),
                    e
                );
            }
        }
    } else {
        tracing::info!(
            "wintun.dll not found, extracting embedded DLL ({} bytes) to {}",
            WINTUN_DLL_BYTES.len(),
            dll_path.display()
        );
    }

    // Never truncate a stale driver in place. A failed extraction must leave
    // a complete file for a concurrent instance and for the next start.
    install_bundled_driver(&dll_path, WINTUN_DLL_BYTES).context(
        "Cannot install Wintun. Check the application folder permissions and close other instances",
    )?;

    tracing::info!("wintun.dll installed at {}", dll_path.display());
    Ok(dll_path)
}

#[cfg(any(target_os = "windows", test))]
fn install_bundled_driver(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    anyhow::ensure!(std::fs::read(path)? == bytes, "Wintun verification failed");
    Ok(())
}

#[test]
fn driver_replacement_preserves_other_links_and_removes_staging_files() {
    let dir = std::env::temp_dir().join(format!("driver-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("wintun.dll");
    let old = dir.join("old.dll");
    std::fs::write(&old, b"stale").unwrap();
    std::fs::hard_link(&old, &path).unwrap();
    install_bundled_driver(&path, b"bundled").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"bundled");
    assert_eq!(std::fs::read(&old).unwrap(), b"stale");
    assert_eq!(dir.read_dir().unwrap().count(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// On non-Windows platforms, this is a no-op.
#[cfg(not(target_os = "windows"))]
pub async fn ensure_wintun_dll() -> Result<std::path::PathBuf> {
    Ok(std::path::PathBuf::from("/dev/net/tun"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovered_fake_family_controls_route_and_direct_dials() {
        use crate::config::dns::AddressStrategy::{Ipv6Only, PreferIpv4, PreferIpv6};
        use crate::dns::{
            DnsConfig, direct_resolver, scoped_direct_resolve, with_direct_destination,
        };
        use crate::router::{MatchRule, RouteAction, RuleSet};

        let host = "dual.test";
        let real_v4: IpAddr = "192.0.2.10".parse().unwrap();
        let real_v6: IpAddr = "2001:db8::10".parse().unwrap();
        let pool = FakeIpPool::new();
        let fake_v4 = IpAddr::V4(pool.allocate(host).unwrap());
        let fake_v6 = IpAddr::V6(pool.allocate_v6(host).unwrap());
        let names = TunDnsTarget {
            pool: Some(&pool),
            domestic: None,
        };
        let mut rules = RuleSet::new();
        rules.add_rule(
            MatchRule::IpCidr {
                addr: real_v4,
                prefix_len: 32,
            },
            RouteAction::Direct,
        );
        rules.add_rule(MatchRule::MatchAll, RouteAction::Proxy);
        let router = Router::new(rules);
        for (strategy, client_ipv4_only, token, real, action, qtype) in [
            (PreferIpv6, false, fake_v4, real_v4, RouteAction::Direct, 1),
            (PreferIpv4, false, fake_v6, real_v6, RouteAction::Proxy, 28),
            (Ipv6Only, true, fake_v4, real_v4, RouteAction::Direct, 1),
        ] {
            let mut resolver = DnsResolver::with_config(DnsConfig {
                hosts: [(host.to_owned(), vec![fake_v6, fake_v4, real_v6, real_v4])]
                    .into_iter()
                    .collect(),
                strategy,
                client_ipv4_only,
                ..Default::default()
            });
            resolver.set_fakeip(pool.clone());
            let name = names.dial_host(token, Some(&router)).unwrap();
            assert_eq!(name, host);
            resolver
                .scope(super::super::routing::with_tun_family(Some(token), async {
                    assert_eq!(router.route_resolving(&name, 443).await, action);
                    with_direct_destination(&name, async {
                        assert_eq!(scoped_direct_resolve(&name).await.unwrap().unwrap(), [real]);
                        let (resolver, family) = direct_resolver(&name).unwrap();
                        assert_eq!(resolver.dial_query_types(family), (qtype, None));
                        assert_eq!(
                            resolver
                                .resolve_qtype_for_family(&name, qtype, family)
                                .await
                                .unwrap(),
                            [real]
                        );
                    })
                    .await;
                }))
                .await;
            if client_ipv4_only {
                assert!(
                    resolver
                        .resolve_with_qtype(host, 1)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn test_tun_supported() {
        // On Linux/macOS/Windows, TUN should be reported as supported
        assert!(tun_supported());
    }

    #[test]
    fn test_tun_requirements_not_empty() {
        let req = tun_requirements();
        assert!(!req.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_macos_shell_quoting() {
        assert_eq!(shell_single_quote("abc"), "'abc'");
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
        assert_eq!(applescript_double_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn test_resolve_to_ipv4() {
        let addrs = resolve_to_ipv4("localhost");
        assert!(
            addrs.contains(&Ipv4Addr::LOCALHOST),
            "localhost should resolve to 127.0.0.1"
        );
    }

    #[test]
    fn test_default_gateway_detection() {
        // This test verifies gateway detection works on the current system
        match get_default_gateway() {
            Ok((gw, iface)) => {
                assert!(!iface.is_empty(), "interface name should not be empty");
                // Gateway should not be 0.0.0.0 (that indicates no gateway)
                tracing::info!("Detected gateway: {} via {}", gw, iface);
            }
            Err(e) => {
                // Acceptable in some CI environments with no default route
                tracing::warn!("No default gateway (may be expected in CI): {}", e);
            }
        }
    }

    #[test]
    fn test_validate_tun_environment() {
        // Just verify it doesn't panic; result depends on the runtime environment
        let result = validate_tun_environment();
        tracing::info!("validate_tun_environment: {:?}", result);
    }

    #[test]
    fn test_addr_to_host_port() {
        let addr: SocketAddr = "1.2.3.4:443".parse().unwrap();
        let (host, port) = addr_to_host_port(&addr);
        assert_eq!(host, "1.2.3.4");
        assert_eq!(port, 443);
    }

    // ─── IPv6 support tests ───

    #[test]
    fn test_tun_tcp_mss() {
        // Must leave room for the larger IPv6 header (40) + TCP header (20).
        assert_eq!(tun_tcp_mss(1500), 1440);
        assert_eq!(tun_tcp_mss(1400), 1340);
        assert_eq!(tun_tcp_mss(1280), 1220);
    }

    #[tokio::test]
    async fn domestic_hint_obeys_port_and_ip_rules_and_builtin_exit() {
        use crate::config::model::BuiltinRoute;
        use crate::router::{MatchRule, RouteAction};
        let ip: IpAddr = "2001:db8::44".parse().unwrap();
        let names = TunDnsTarget {
            pool: None,
            domestic: Some("cdn.example.invalid".into()),
        };
        super::super::routing::with_tun_destination(Some(ip), true, async {
            for (exit, expected) in [
                (BuiltinRoute::Direct, RouteAction::Direct),
                (BuiltinRoute::Proxy, RouteAction::Proxy),
                (BuiltinRoute::Reject, RouteAction::Reject),
            ] {
                let router =
                    Router::new(crate::router::rule_mode_with_builtin(&[], &[], true, exit));
                let host = names.dial_host(ip, Some(&router)).unwrap();
                assert_eq!(router.route_resolving(&host, 443).await, expected);
            }
            let mut rules = crate::router::RuleSet::new();
            rules.add_rule(
                MatchRule::DstPort { min: 443, max: 443 },
                RouteAction::Proxy,
            );
            rules.add_rule(
                MatchRule::IpCidr {
                    addr: ip,
                    prefix_len: 128,
                },
                RouteAction::Reject,
            );
            rules.add_rule(MatchRule::DomesticHint, RouteAction::Direct);
            let router = Router::new(rules);
            let host = names.dial_host(ip, Some(&router)).unwrap();
            assert_eq!(router.route_resolving(&host, 443).await, RouteAction::Proxy);
            assert_eq!(router.route_resolving(&host, 80).await, RouteAction::Reject);
        })
        .await;
    }

    #[test]
    fn test_tun_ipv6_constants_are_ula() {
        // fc00::/7 marks Unique Local Addresses (RFC 4193).
        assert_eq!(TUN_IPV6.segments()[0] & 0xfe00, 0xfc00);
        assert_eq!(TUN_GATEWAY_V6.segments()[0] & 0xfe00, 0xfc00);
        // Both addresses share the configured /64 prefix and are distinct.
        assert_eq!(&TUN_IPV6.segments()[..4], &TUN_GATEWAY_V6.segments()[..4]);
        assert_ne!(TUN_IPV6, TUN_GATEWAY_V6);
        assert_eq!(TUN_PREFIX_V6, 64);
    }

    #[test]
    fn test_resolve_to_ips_localhost() {
        let ips = resolve_to_ips("localhost");
        assert!(
            ips.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "localhost should resolve to 127.0.0.1, got {:?}",
            ips
        );
    }

    #[test]
    fn test_split_by_family() {
        let mixed = vec![
            IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)),
            IpAddr::V6("2001:db8::1".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8)),
            IpAddr::V6("fd00::1".parse().unwrap()),
        ];
        let (v4, v6) = split_by_family(&mixed);
        assert_eq!(
            v4,
            vec![Ipv4Addr::new(1, 2, 3, 4), Ipv4Addr::new(5, 6, 7, 8)]
        );
        assert_eq!(
            v6,
            vec![
                "2001:db8::1".parse::<Ipv6Addr>().unwrap(),
                "fd00::1".parse::<Ipv6Addr>().unwrap()
            ]
        );
        assert!(split_by_family(&[]).0.is_empty());
    }

    #[test]
    fn test_scoped_v6_gateway() {
        let ll: Ipv6Addr = "fe80::1".parse().unwrap();
        assert_eq!(scoped_v6_gateway(&ll, "en0"), "fe80::1%en0");
        let global: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(scoped_v6_gateway(&global, "en0"), "2001:db8::1");
    }

    #[test]
    fn test_parse_linux_v6_default_route() {
        let out = "default via fe80::1 dev eth0 proto ra metric 1024 pref medium\n";
        let (gw, iface) = gateway::linux_ip::<Ipv6Addr>(out).unwrap();
        assert_eq!(gw, "fe80::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(iface, "eth0");

        // Multiple defaults: first usable one wins.
        let out = "default dev tun0 metric 3\ndefault via 2001:db8::1 dev wlan0 proto static\n";
        let (gw, iface) = gateway::linux_ip::<Ipv6Addr>(out).unwrap();
        assert_eq!(gw, "2001:db8::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(iface, "wlan0");

        assert!(gateway::linux_ip::<Ipv6Addr>("").is_none());
        assert!(gateway::linux_ip::<Ipv6Addr>("default via :: dev eth0\n").is_none());
        assert!(gateway::linux_ip::<Ipv6Addr>("garbage\n").is_none());
    }

    #[test]
    fn test_parse_macos_v6_route_get() {
        let out = "   route to: ::\ndestination: ::\n       mask: ::\n\
                    gateway: fe80::1%en0\n  interface: en0\n";
        let (gw, iface) = parse_macos_v6_route_get(out).unwrap();
        assert_eq!(gw, "fe80::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(iface, "en0");

        assert!(parse_macos_v6_route_get("gateway: ::\ninterface: en0\n").is_none());
        assert!(parse_macos_v6_route_get("interface: en0\n").is_none());
        assert!(parse_macos_v6_route_get("").is_none());
    }

    #[test]
    fn test_parse_windows_ps_v6_gateway() {
        let (gw, iface) = parse_windows_ps_v6_gateway("fe80::1|Ethernet\r\n").unwrap();
        assert_eq!(gw, "fe80::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(iface, "Ethernet");

        let (gw, iface) = parse_windows_ps_v6_gateway("2001:db8::1|Wi-Fi\n").unwrap();
        assert_eq!(gw, "2001:db8::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(iface, "Wi-Fi");

        assert!(parse_windows_ps_v6_gateway("::|Ethernet").is_none());
        assert!(parse_windows_ps_v6_gateway("fe80::1|").is_none());
        assert!(parse_windows_ps_v6_gateway("").is_none());
        assert!(parse_windows_ps_v6_gateway("no-pipe-here").is_none());
    }

    #[test]
    fn tun_ipv6_inherited_disable_is_turned_on_for_this_device_only() {
        assert_eq!(tun_ipv6_enable_action(Some("1\n")), TunIpv6Enable::TurnOn);
        assert_eq!(tun_ipv6_enable_action(Some("0")), TunIpv6Enable::AlreadyOn);
        assert_eq!(tun_ipv6_enable_action(None), TunIpv6Enable::Missing);
    }

    #[test]
    fn linux_tun_routes_cover_both_halves_and_leave_physical_default_intact() {
        assert_eq!(LINUX_TUN_PREFIXES, ["0.0.0.0/1", "128.0.0.0/1"]);
        for prefix in LINUX_TUN_PREFIXES {
            for op in ["add", "del"] {
                assert_eq!(
                    linux_tun_route(op, prefix, "tun5"),
                    [
                        "route",
                        op,
                        prefix,
                        "via",
                        "10.10.0.1",
                        "dev",
                        "tun5",
                        "metric",
                        "10"
                    ]
                );
            }
        }
    }

    #[test]
    fn test_linux_v6_command_builders() {
        let gw: Ipv6Addr = "fe80::1".parse().unwrap();
        let dns: Ipv6Addr = "2001:4860:4860::8888".parse().unwrap();

        assert_eq!(
            linux_v6_addr_args("tun0"),
            vec![
                "-6",
                "addr",
                "replace",
                "fd9a:4c2e:17b0::2/64",
                "dev",
                "tun0"
            ]
        );
        assert_eq!(
            linux_v6_default_add_args(&TUN_GATEWAY_V6, "tun0"),
            vec![
                "-6",
                "route",
                "add",
                "default",
                "via",
                "fd9a:4c2e:17b0::1",
                "dev",
                "tun0",
                "metric",
                "3"
            ]
        );
        assert_eq!(
            linux_v6_default_del_args(&TUN_GATEWAY_V6, "tun0"),
            vec![
                "-6",
                "route",
                "del",
                "default",
                "via",
                "fd9a:4c2e:17b0::1",
                "dev",
                "tun0"
            ]
        );
        assert_eq!(
            linux_v6_bypass_args("add", &dns, &gw, "eth0"),
            vec![
                "-6",
                "route",
                "add",
                "2001:4860:4860::8888/128",
                "via",
                "fe80::1",
                "dev",
                "eth0"
            ]
        );
        assert_eq!(
            linux_v6_bypass_args("del", &dns, &gw, "eth0"),
            vec![
                "-6",
                "route",
                "del",
                "2001:4860:4860::8888/128",
                "via",
                "fe80::1",
                "dev",
                "eth0"
            ]
        );
    }

    #[test]
    fn test_macos_v6_command_builders() {
        let dns: Ipv6Addr = "2001:4860:4860::8888".parse().unwrap();

        assert_eq!(
            macos_v6_addr_args("utun3"),
            vec!["utun3", "inet6", "fd9a:4c2e:17b0::2", "prefixlen", "64"]
        );
        assert_eq!(
            macos_v6_change_default_args("fd9a:4c2e:17b0::1"),
            vec!["-n", "change", "-inet6", "default", "fd9a:4c2e:17b0::1"]
        );

        assert_eq!(
            macos_v6_add_default_args("fe80::1%en0"),
            vec!["-n", "add", "-inet6", "default", "fe80::1%en0"]
        );
        assert_eq!(
            macos_v6_bypass_args("add", &dns, "fe80::1%en0"),
            vec![
                "-n",
                "add",
                "-inet6",
                "-host",
                "2001:4860:4860::8888",
                "fe80::1%en0"
            ]
        );
        assert_eq!(
            macos_v6_bypass_args("delete", &dns, "fe80::1%en0"),
            vec![
                "-n",
                "delete",
                "-inet6",
                "-host",
                "2001:4860:4860::8888",
                "fe80::1%en0"
            ]
        );
    }

    #[test]
    fn test_windows_v6_command_builders() {
        let gw: Ipv6Addr = "fe80::1".parse().unwrap();
        let dns: Ipv6Addr = "2001:4860:4860::8888".parse().unwrap();

        assert_eq!(
            windows_v6_addr_args("sockrocket-tun"),
            vec![
                "interface",
                "ipv6",
                "set",
                "address",
                "interface=sockrocket-tun",
                "address=fd9a:4c2e:17b0::2/64"
            ]
        );
        assert_eq!(
            windows_v6_set_iface_metric_args("sockrocket-tun"),
            vec![
                "interface",
                "ipv6",
                "set",
                "interface",
                "interface=sockrocket-tun",
                "metric=5",
                "store=active"
            ]
        );
        assert_eq!(
            windows_v6_add_default_args("sockrocket-tun", &TUN_GATEWAY_V6, Some(3)),
            vec![
                "interface",
                "ipv6",
                "add",
                "route",
                "prefix=::/0",
                "interface=sockrocket-tun",
                "nexthop=fd9a:4c2e:17b0::1",
                "metric=3",
                "store=active"
            ]
        );

        assert_eq!(
            windows_v6_del_default_args("sockrocket-tun"),
            vec![
                "interface",
                "ipv6",
                "delete",
                "route",
                "prefix=::/0",
                "interface=sockrocket-tun"
            ]
        );
        assert_eq!(
            windows_v6_bypass_add_args(&dns, "Ethernet", &gw),
            vec![
                "interface",
                "ipv6",
                "add",
                "route",
                "prefix=2001:4860:4860::8888/128",
                "interface=Ethernet",
                "nexthop=fe80::1",
                "metric=5",
                "store=active"
            ]
        );
        assert_eq!(
            windows_v6_bypass_del_args(&dns, "Ethernet", &gw),
            vec![
                "interface",
                "ipv6",
                "delete",
                "route",
                "prefix=2001:4860:4860::8888/128",
                "interface=Ethernet",
                "nexthop=fe80::1",
                "store=active"
            ]
        );
    }

    #[test]
    fn test_icmpv6_echo_reply_roundtrip() {
        use etherparse::{IcmpEchoHeader, Icmpv6Type};

        let src: Ipv6Addr = "fd9a:4c2e:17b0::2".parse().unwrap();
        let dst: Ipv6Addr = "2001:4860:4860::8888".parse().unwrap();

        // Build a real echo request: header + payload, with a valid checksum.
        let echo = IcmpEchoHeader { id: 0x1234, seq: 7 };
        let mut req = Icmpv6Header::new(Icmpv6Type::EchoRequest(echo));
        let req_payload = b"sockrocket-ping";
        req.update_checksum(src.octets(), dst.octets(), req_payload)
            .unwrap();
        let mut req_bytes = req.to_bytes().to_vec();
        req_bytes.extend_from_slice(req_payload);

        // The reply is addressed dst -> src (the request's endpoints swapped).
        let reply = icmpv6_echo_reply(&req_bytes, dst, src).expect("echo reply");

        let (reply_header, reply_payload) = Icmpv6Header::from_slice(&reply).unwrap();
        match reply_header.icmp_type {
            Icmpv6Type::EchoReply(h) => {
                assert_eq!(h.id, 0x1234);
                assert_eq!(h.seq, 7);
            }
            other => panic!("expected EchoReply, got {:?}", other),
        }
        assert_eq!(reply_payload, req_payload);
        assert_ne!(reply_header.checksum, 0, "checksum must be filled in");
    }

    #[test]
    fn test_icmpv6_non_echo_dropped() {
        // NDP router solicitation (type 133) must not be answered.
        let rs = [133u8, 0, 0, 0, 0, 0, 0, 0];
        let a: Ipv6Addr = "fe80::1".parse().unwrap();
        let b: Ipv6Addr = "ff02::2".parse().unwrap();
        assert!(icmpv6_echo_reply(&rs, a, b).is_none());

        // Truncated garbage must not be answered either.
        assert!(icmpv6_echo_reply(&[128u8, 0], a, b).is_none());
        assert!(icmpv6_echo_reply(&[], a, b).is_none());
    }

    /// A UDP association must serve multiple DNS queries: the handler loops
    /// until the association closes instead of answering once and shutting
    /// down. Malformed (but ≥12-byte) packets get a FORMERR response without
    /// touching the network, which keeps this test offline.
    #[test]
    fn macos_unscoped_fallback_is_not_an_existing_physical_scoped_default() {
        let unscoped =
            "gateway: 192.0.2.1\ninterface: en1\nflags: <UP,GATEWAY,DONE,STATIC,GLOBAL>\n";
        assert!(!has_macos_scoped_default(unscoped, "en1"));
        let scoped =
            "gateway: 192.0.2.1\ninterface: en1\nflags: <UP,GATEWAY,DONE,STATIC,IFSCOPE>\n";
        assert!(has_macos_scoped_default(scoped, "en1"));
        assert!(!has_macos_scoped_default(scoped, "en0"));
        assert!(!has_macos_scoped_default(
            "interface: en1\nflags: <NOTIFSCOPE>",
            "en1"
        ));
    }

    #[test]
    fn macos_physical_default_is_scoped_and_removed_symmetrically() {
        let gateway = "192.0.2.1".parse().unwrap();
        let add = macos_scoped_v4_args("add", "en1", &gateway);
        let remove = macos_scoped_v4_args("delete", "en1", &gateway);
        assert_eq!(
            add,
            vec!["-n", "add", "-ifscope", "en1", "default", "192.0.2.1"]
        );
        assert_eq!(&add[2..], &remove[2..]);
    }

    #[test]
    fn route_journal_records_gateway_until_cleanup() {
        let dir = std::env::temp_dir().join(format!("sockrocket-routes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tun-routes.yaml");
        set_route_journal_path(path.clone());
        let mut state = TunExitState {
            session: 99,
            tun_name: "tun0".into(),
            scoped_default_v4: false,
            orig_gateway: "192.0.2.1".parse().unwrap(),
            orig_iface: "en0".into(),
            bypass_ips: vec!["192.0.2.10".parse().unwrap()],
            v6: None,
        };
        save_tun_exit_state(&state).unwrap();
        state.bypass_ips.push("198.51.100.7".parse().unwrap());
        save_tun_exit_state(&state).unwrap();
        let restored = take_exit_state(None).unwrap();
        assert_eq!(restored.session, state.session);
        assert_eq!(restored.bypass_ips, state.bypass_ips);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("192.0.2.1"), "{text}");
        assert!(text.contains("en0"), "{text}");
        assert!(text.contains(&std::process::id().to_string()), "{text}");
        clear_tun_exit_state();
        assert!(!path.exists());
        if let Ok(mut slot) = route_journal_slot().lock() {
            *slot = None;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A failed/closed TCP flow must not poison acceptance of later flows.
    // Exercise the real ipstack with synthetic packets; no TUN or network.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_tun_sessions_do_not_block_new_connections() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            // Preserve packet boundaries: a byte-stream duplex can coalesce
            // the delayed ACK and next SYN into one invalid device read.
            struct PacketDevice(tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>);
            impl tokio::io::AsyncRead for PacketDevice {
                fn poll_read(
                    mut self: std::pin::Pin<&mut Self>,
                    cx: &mut std::task::Context<'_>,
                    buf: &mut tokio::io::ReadBuf<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    match self.0.poll_recv(cx) {
                        std::task::Poll::Ready(Some(packet)) => {
                            buf.put_slice(&packet);
                            std::task::Poll::Ready(Ok(()))
                        }
                        std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                }
            }
            impl tokio::io::AsyncWrite for PacketDevice {
                fn poll_write(
                    self: std::pin::Pin<&mut Self>,
                    _: &mut std::task::Context<'_>,
                    data: &[u8],
                ) -> std::task::Poll<std::io::Result<usize>> {
                    std::task::Poll::Ready(Ok(data.len()))
                }
                fn poll_flush(
                    self: std::pin::Pin<&mut Self>,
                    _: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Ready(Ok(()))
                }
                fn poll_shutdown(
                    self: std::pin::Pin<&mut Self>,
                    _: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Ready(Ok(()))
                }
            }
            let (client, packets) = tokio::sync::mpsc::unbounded_channel();
            let device = PacketDevice(packets);
            let mut stack = ipstack::IpStack::new(IpStackConfig::default(), device);
            for port in 20000..20032 {
                let builder = etherparse::PacketBuilder::ipv4([192, 0, 2, 2], [198, 18, 0, 2], 64)
                    .tcp(port, 443, 1000, 32768);
                let mut syn = Vec::new();
                builder.syn().write(&mut syn, &[]).unwrap();
                client.send(syn).unwrap();
                let stream = stack.accept().await.unwrap();
                assert!(matches!(stream, IpStackStream::Tcp(_)));
                drop(stream);
                // A delayed ACK may race asynchronous session removal. It
                // must not terminate the packet loop or stall the next SYN.
                let mut late_ack = Vec::new();
                etherparse::PacketBuilder::ipv4([192, 0, 2, 2], [198, 18, 0, 2], 64)
                    .tcp(port, 443, 1001, 32768)
                    .ack(1)
                    .write(&mut late_ack, &[])
                    .unwrap();
                client.send(late_ack).unwrap();
            }
        })
        .await
        .expect("closed flows must not stall TUN acceptance");
    }

    #[tokio::test]
    async fn dropping_unpolled_tun_signals_graceful_cleanup() {
        let shutdown = Arc::new(Notify::new());
        let notify = shutdown.clone();
        let (done, finished) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            notify.notified().await;
            let _ = done.send(());
        });
        let tun = TunProxy {
            routing: RoutingState::new(None),
            running: Arc::new(AtomicBool::new(true)),
            handle: Some(handle),
            tun_name: "test-only".into(),
            shutdown,
            ipv6_gateway: None,
            unexpected_exit_rx: None,
        };
        drop(tun);
        tokio::time::timeout(std::time::Duration::from_secs(1), finished)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn test_tun_dns_multiple_queries_per_association() {
        let (mut device, tun) = tokio::io::duplex(4096);
        let mut stack = ipstack::IpStack::new(Default::default(), tun);
        let encode = |bytes: &[u8]| {
            let mut packet = Vec::new();
            etherparse::PacketBuilder::ipv6([1; 16], [2; 16], 64)
                .udp(40000, 53)
                .write(&mut packet, bytes)
                .unwrap();
            packet
        };
        // A legal empty UDP message is an invalid DNS query. It must not
        // close the association carrying the following queries.
        device.write_all(&encode(&[])).await.unwrap();
        let ipstack::IpStackStream::Udp(mut udp) = stack.accept().await.unwrap() else {
            panic!("expected a DNS association");
        };
        let handle =
            tokio::spawn(async move { handle_tun_dns(&mut udp, &DnsResolver::new()).await });
        let mut bad = [0; 13];
        bad[12] = 0xff;
        for id in [0x1234u16, 0x1235] {
            bad[..2].copy_from_slice(&id.to_be_bytes());
            device.write_all(&encode(&bad)).await.unwrap();
            let mut wire = [0; 256];
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), device.read(&mut wire))
                .await
                .unwrap()
                .unwrap();
            let reply = etherparse::SlicedPacket::from_ip(&wire[..n]).unwrap();
            let Some(etherparse::TransportSlice::Udp(response)) = reply.transport else {
                panic!("expected a UDP response");
            };
            assert_eq!(&response.payload()[..2], &id.to_be_bytes());
            assert_eq!(response.payload()[3] & 15, 1);
        }
        // TUN shutdown cancels accepted session tasks before dropping the device.
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn tun_dns_retries_truncated_udp_over_local_tcp() {
        async fn read_packet(device: &mut tokio::io::DuplexStream) -> Vec<u8> {
            let mut bytes = vec![0; 20];
            device.read_exact(&mut bytes).await.unwrap();
            bytes.resize(u16::from_be_bytes([bytes[2], bytes[3]]) as usize, 0);
            device.read_exact(&mut bytes[20..]).await.unwrap();
            bytes
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut config = crate::DnsConfig::default();
            let host = "large.example.test";
            let ips: Vec<_> = (1..=40)
                .map(|n| IpAddr::V4(Ipv4Addr::new(192, 0, 2, n)))
                .collect();
            config.hosts.insert(host.into(), ips.clone());
            let resolver = Arc::new(DnsResolver::with_config(config));
            let spawn = |stream| {
                tokio::spawn(handle_tun_stream(
                    stream,
                    SharedOutbound::direct(),
                    resolver.clone(),
                    None,
                    None,
                    Default::default(),
                    (Arc::new(AtomicUsize::new(0)), 16),
                ))
            };
            let (mut device, tun) = tokio::io::duplex(8192);
            let mut stack = ipstack::IpStack::new(Default::default(), tun);
            let ip = || etherparse::PacketBuilder::ipv4([192, 0, 2, 4], [192, 0, 2, 53], 64);
            let query = crate::dns::wire::build_dns_query(host, 1);
            let mut packet = Vec::new();
            ip().udp(40000, 53).write(&mut packet, &query).unwrap();
            device.write_all(&packet).await.unwrap();
            let udp = spawn(stack.accept().await.unwrap());
            let bytes = read_packet(&mut device).await;
            let Some(etherparse::TransportSlice::Udp(reply)) =
                etherparse::SlicedPacket::from_ip(&bytes).unwrap().transport
            else {
                panic!("expected DNS/UDP");
            };
            assert_ne!(reply.payload()[2] & 2, 0);
            assert_eq!(&reply.payload()[..2], &query[..2]);
            udp.abort();

            let tcp = || ip().tcp(40001, 53, 1001, 32768);
            packet.clear();
            ip().tcp(40001, 53, 1000, 32768)
                .syn()
                .write(&mut packet, &[])
                .unwrap();
            device.write_all(&packet).await.unwrap();
            let worker = spawn(stack.accept().await.unwrap());
            let bytes = read_packet(&mut device).await;
            let Some(etherparse::TransportSlice::Tcp(syn_ack)) =
                etherparse::SlicedPacket::from_ip(&bytes).unwrap().transport
            else {
                panic!("expected SYN/ACK");
            };
            assert!(syn_ack.syn() && syn_ack.ack());
            let ack = syn_ack.sequence_number().wrapping_add(1);
            let mut frame = (query.len() as u16).to_be_bytes().to_vec();
            frame.extend_from_slice(&query);
            packet.clear();
            tcp().ack(ack).write(&mut packet, &frame).unwrap();
            device.write_all(&packet).await.unwrap();
            let mut response = Vec::new();
            loop {
                let bytes = read_packet(&mut device).await;
                let Some(etherparse::TransportSlice::Tcp(segment)) =
                    etherparse::SlicedPacket::from_ip(&bytes).unwrap().transport
                else {
                    panic!("expected DNS/TCP");
                };
                response.extend_from_slice(segment.payload());
                if response.len() >= 2
                    && response.len()
                        >= 2 + usize::from(u16::from_be_bytes([response[0], response[1]]))
                {
                    break;
                }
            }
            let expected = crate::dns::build_dns_response_with_ttl(&query, &ips, 5).unwrap();
            assert!(expected.len() > 512);
            assert_eq!(&response[2..], expected);
            worker.abort();
        })
        .await
        .expect("local DNS-over-TCP retry should finish");
    }

    #[test]
    fn test_find_cmd_known() {
        // `ls` should be findable on any Unix system
        #[cfg(not(target_os = "windows"))]
        {
            let result = find_cmd("ls");
            assert!(result.is_some(), "ls should be found on Unix");
        }
    }

    /// Smoke test: create a TUN device, verify name, then stop.
    /// Requires root and /dev/net/tun — skipped automatically if unavailable.
    #[tokio::test]
    async fn test_tun_create_and_stop() {
        if validate_tun_environment().is_err() {
            eprintln!("Skipping TUN smoke test (environment not suitable)");
            return;
        }

        let outbound = SharedOutbound::direct();
        let tun = match TunProxy::start(outbound, None, None) {
            Ok(t) => t,
            Err(e) => {
                // WinTun or similar driver may not be installed in CI — skip gracefully
                eprintln!("Skipping TUN smoke test (driver unavailable): {e}");
                return;
            }
        };
        let name = tun.tun_name().to_string();
        assert!(!name.is_empty(), "TUN device name should not be empty");

        let info = tun.route_info();
        assert_eq!(info.tun_gateway, TUN_GATEWAY);

        tun.stop().await;
    }
}
