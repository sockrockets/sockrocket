//! Periodic health checking of the active proxy node, with optional
//! automatic failover to the lowest-latency reachable node.
//!
//! The monitor snapshots the current [`SwappableOutbound`] and checks its
//! default proxy with HTTPS, independently of domain routing rules. After `failure_threshold`
//! consecutive failures it first tries a fresh session on the same HY2 node.
//! If that fails and `auto_switch` is on, it compares candidate
//! HTTPS probes within a time budget and swaps the shared outbound to the best
//! one, provided the active node still fails a final confirmation. Healthy
//! nodes are kept regardless of candidate latency; recovered nodes are not
//! replaced after the candidate search. The local listeners keep running untouched.
//!
//! On start it runs a short **startup burst** (two probes a few seconds
//! apart) before settling into `interval_secs`, so a dead active node after
//! boot or TUN re-enable fails over within seconds instead of waiting a
//! full interval.
//!
//! Monitoring and failover have separate switches. Monitoring alone never switches.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::model::{HealthCheckConfig, Node};
use crate::proxy::connector::{SharedOutbound, SwappableOutbound};
use crate::proxy::factory::create_outbound_unwarmed;
use crate::proxy::speedtest::https_health_probe;

/// Timeout for a single health probe of the active node.
const PROBE_TIMEOUT_SECS: u64 = 5;
/// Bound the entire recovery, including fresh DNS and all candidate probes.
const RECOVERY_BUDGET: Duration = Duration::from_secs(8);
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(45);
/// Timeout for testing one candidate node during failover.
const CANDIDATE_TIMEOUT_SECS: u64 = 5;
/// How many probes to run back-to-back at monitor start (boot / restart /
/// TUN re-enable) before settling into `interval_secs`.
const STARTUP_BURST: u32 = 2;
/// Gap between startup-burst probes (seconds). Short enough that a dead
/// active node fails over within a few seconds of start.
const STARTUP_GAP_SECS: u64 = 3;

/// Builds the full outbound for a node, applying the caller's routing/mode
/// policy (rule routing, direct mode, …). Returns `None` when the outbound
/// cannot be constructed.
pub type OutboundFactory = Arc<dyn Fn(&Node) -> Option<SharedOutbound> + Send + Sync>;

/// Everything the monitor needs; a snapshot taken when it is (re)started.
pub struct HealthCheckSetup {
    pub config: HealthCheckConfig,
    /// Candidate nodes for failover.
    pub nodes: Vec<Node>,
    /// Index of the currently active node (informational).
    pub active_node: Option<usize>,
    /// The shared outbound the proxy servers use; failover swaps its inner
    /// connector so listeners stay up.
    pub swappable: Arc<SwappableOutbound>,
    /// Rebuilds a policy-compliant outbound for a given node.
    pub outbound_factory: OutboundFactory,
}

impl HealthCheckSetup {
    /// Keep the published routing policy and group caches when replacing
    /// the default proxy. No configuration or extra rule snapshot is needed.
    pub fn for_live_proxy(
        config: HealthCheckConfig,
        nodes: Vec<Node>,
        active_node: Option<usize>,
        swappable: Arc<SwappableOutbound>,
    ) -> Self {
        let live = swappable.clone();
        Self {
            config,
            nodes,
            active_node,
            swappable,
            outbound_factory: Arc::new(move |node| {
                let base = super::factory::create_outbound(node).ok()?;
                let current = live.current();
                Some(
                    current
                        .0
                        .with_default_proxy(base.clone())
                        .unwrap_or_else(|| if current.0.is_direct() { current } else { base }),
                )
            }),
        }
    }
}

/// Health check progress, for UIs and logs.
#[derive(Debug, Clone, PartialEq)]
pub enum HealthEvent {
    /// Active node probe succeeded.
    ProbeOk { latency_ms: u32 },
    /// Active node probe failed; carries the consecutive failure count.
    ProbeFailed {
        consecutive_failures: u32,
        error: String,
    },
    /// Failover completed: the active outbound now points at this node.
    AutoSwitched {
        node_index: usize,
        node_name: String,
        node_key: String,
        /// Identity of the failed node, for conditional persistence after a manual edit.
        previous_node_key: Option<String>,
        latency_ms: u32,
    },
    /// Failover was attempted but no candidate node was reachable.
    SwitchFailed { reason: String },
}

// The service owns quarantine deadlines across monitor restarts. Node
// indices can change on a subscription refresh; aliases share a fingerprint.
pub(super) type Avoided =
    Arc<std::sync::Mutex<std::collections::HashMap<String, tokio::time::Instant>>>;

/// Counts consecutive probe failures and decides when to fail over.
struct FailureTracker {
    threshold: u32,
    consecutive: u32,
    candidate_cursor: usize,
    current: Option<usize>,
    avoided: Avoided,
    last_outbound: Option<SharedOutbound>,
    last_recovery: Option<tokio::time::Instant>,
}

impl FailureTracker {
    fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            consecutive: 0,
            candidate_cursor: 0,
            current: None,
            avoided: Default::default(),
            last_outbound: None,
            last_recovery: None,
        }
    }

    fn recovery_node<'a>(&self, nodes: &'a [Node], active: &SharedOutbound) -> Option<&'a Node> {
        let node = nodes.get(self.current?)?;
        if active.0.is_direct()
            || !matches!(
                node.protocol,
                crate::config::model::ProxyProtocol::Hysteria2 { .. }
            )
            || active.0.name() != node.protocol.name()
            || node
                .extra
                .get(crate::config::v2ray::UDP_ONLY)
                .is_some_and(|v| v == "true")
            || self
                .last_recovery
                .is_some_and(|at| at.elapsed() < RECOVERY_COOLDOWN)
        {
            return None;
        }
        Some(node)
    }

    fn record_success(&mut self) {
        self.consecutive = 0;
    }

    /// Returns `true` once the failure threshold is reached.
    fn record_failure(&mut self) -> bool {
        self.consecutive = self.consecutive.saturating_add(1);
        self.consecutive >= self.threshold
    }

    fn reset(&mut self) {
        self.consecutive = 0;
    }
}

/// Running health check task. Stops cleanly on [`HealthMonitor::stop`] or drop.
///
/// The events channel is owned by [`ProxyService`](super::service::ProxyService)
/// and passed in, NOT created per monitor: monitor restarts (config reloads)
/// must not strand subscribers — a fresh channel per spawn would drop the old
/// sender and silently kill every existing receiver (observed in the field:
/// a config reload at runtime froze sockrocket_health.json updates for hours while
/// probing continued).
pub struct HealthMonitor {
    shutdown_tx: Option<watch::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
}

impl HealthMonitor {
    /// Spawn the monitor loop. Does nothing by itself when
    /// `setup.config.enabled` is false — callers should check beforehand.
    pub fn spawn(setup: HealthCheckSetup, events_tx: watch::Sender<Option<HealthEvent>>) -> Self {
        Self::spawn_with_avoidance(setup, events_tx, Avoided::default())
    }

    pub(super) fn spawn_with_avoidance(
        setup: HealthCheckSetup,
        events_tx: watch::Sender<Option<HealthEvent>>,
        avoided: Avoided,
    ) -> Self {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // Capture the selection before spawning. A manual change can arrive
        // between this call and the monitor's first poll.
        let mut tracker = FailureTracker::new(setup.config.failure_threshold);
        tracker.current = setup.active_node;
        tracker.last_outbound = Some(setup.swappable.current());
        tracker.avoided = avoided;
        let handle = tokio::spawn(run(setup, shutdown_rx, events_tx, tracker));
        Self {
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        }
    }

    /// Stop the monitor, aborting any in-flight probe with a short deadline.
    pub async fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(h) = self.handle.take() {
            h.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), h).await;
        }
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

// Retry only failed checks, and keep the whole operation cancellation-safe.
async fn confirm_probe<F, Fut>(confirm: bool, mut probe: F) -> anyhow::Result<u32>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<u32>>,
{
    let first = probe().await;
    if first.is_ok() || !confirm {
        return first;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    probe().await
}

/// Run one probe (+ optional failover). Returns `false` when shutdown was
/// signalled mid-probe so the outer loop can exit cleanly.
async fn probe_once(
    setup: &HealthCheckSetup,
    tracker: &mut FailureTracker,
    events_tx: &watch::Sender<Option<HealthEvent>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    probe_once_with(
        setup,
        tracker,
        events_tx,
        shutdown_rx,
        |outbound| async move { https_health_probe(&outbound, PROBE_TIMEOUT_SECS).await },
    )
    .await
}

async fn probe_once_with<F: std::future::Future<Output = anyhow::Result<u32>>>(
    setup: &HealthCheckSetup,
    tracker: &mut FailureTracker,
    events_tx: &watch::Sender<Option<HealthEvent>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    probe: impl Fn(SharedOutbound) -> F + Copy,
) -> bool {
    let snapshot = setup.swappable.current();
    if tracker
        .last_outbound
        .as_ref()
        .is_some_and(|old| !Arc::ptr_eq(&old.0, &snapshot.0))
    {
        // A manual switch owns the decision; do not quarantine the old index.
        tracker.current = None;
        tracker.last_recovery = None;
        tracker.reset();
    }
    tracker.last_outbound = Some(snapshot.clone());
    let probe_outbound = snapshot
        .0
        .default_proxy()
        .unwrap_or_else(|| snapshot.clone());
    // Direct mode has no active proxy to replace. A failed direct probe must
    // never turn a direct connection into a proxied one.
    let auto_switch = setup.config.auto_switch && !probe_outbound.0.is_direct();
    let result = tokio::select! {
        result = confirm_probe(auto_switch, || probe(probe_outbound.clone())) => result,
        _ = shutdown_rx.changed() => return false,
    };
    if !Arc::ptr_eq(&snapshot.0, &setup.swappable.current().0) {
        return true;
    }
    match result {
        Ok(ms) => {
            tracker.record_success();
            let _ = events_tx.send(Some(HealthEvent::ProbeOk { latency_ms: ms }));
        }
        Err(e) => {
            let threshold_reached = tracker.record_failure();
            let consecutive = tracker.consecutive;
            tracing::warn!(
                "health probe failed ({}/{}): {:#}",
                consecutive,
                tracker.threshold,
                e
            );
            let _ = events_tx.send(Some(HealthEvent::ProbeFailed {
                consecutive_failures: consecutive,
                error: format!("{:#}", e),
            }));

            if !threshold_reached {
                return true;
            }
            // The switch controls changing nodes, not repairing this one.
            if let Some(node) = tracker.recovery_node(&setup.nodes, &probe_outbound) {
                tracker.last_recovery = Some(tokio::time::Instant::now());
                let recovery = super::factory::recover_hysteria2(node, probe);
                let recovered = tokio::select! {
                    result = tokio::time::timeout(RECOVERY_BUDGET, recovery) => result,
                    _ = shutdown_rx.changed() => return false,
                };
                if !Arc::ptr_eq(&snapshot.0, &setup.swappable.current().0) {
                    return true;
                }
                if let Ok(Ok((candidate, latency_ms))) = recovered {
                    let outbound = snapshot
                        .0
                        .with_default_proxy(candidate.clone())
                        .unwrap_or(candidate);
                    if setup
                        .swappable
                        .set_if_current(&snapshot, outbound.clone(), None)
                    {
                        tracker.last_outbound = Some(outbound);
                        tracker.record_success();
                        tracing::info!(
                            "health check: recovered selected Hysteria2 node with a new QUIC session ({} ms)",
                            latency_ms
                        );
                        let _ = events_tx.send(Some(HealthEvent::ProbeOk { latency_ms }));
                    }
                    return true;
                }
                tracing::warn!("health check: Hysteria2 recovery found no verified endpoint");
            }
            if !auto_switch {
                return true;
            }
            // Reset so a failed failover does not re-trigger on every tick.
            tracker.reset();
            if let Some(node) = tracker.current.and_then(|i| setup.nodes.get(i)) {
                tracker.avoided.lock().unwrap().insert(
                    crate::config::dedup::node_fingerprint(node),
                    tokio::time::Instant::now() + std::time::Duration::from_secs(120),
                );
            }

            let best = tokio::select! {
                best = tokio::time::timeout(std::time::Duration::from_secs(30), find_replacement(&setup.nodes, tracker)) => best.ok().flatten(),
                _ = shutdown_rx.changed() => return false,
            };
            match best {
                Some((index, ms)) => {
                    // Searching can take tens of seconds. A temporary outage may
                    // have cleared by now; keep the selected global node if it
                    // recovered rather than switching just because a backup works.
                    let recovered = tokio::select! {
                        result = confirm_probe(true, || probe(probe_outbound.clone())) => result,
                        _ = shutdown_rx.changed() => return false,
                    };
                    if !Arc::ptr_eq(&snapshot.0, &setup.swappable.current().0) {
                        return true;
                    }
                    if let Ok(latency_ms) = recovered {
                        tracker.record_success();
                        if let Some(node) = tracker.current.and_then(|i| setup.nodes.get(i)) {
                            tracker
                                .avoided
                                .lock()
                                .unwrap()
                                .remove(&crate::config::dedup::node_fingerprint(node));
                        }
                        let _ = events_tx.send(Some(HealthEvent::ProbeOk { latency_ms }));
                        return true;
                    }
                    let node = &setup.nodes[index];
                    match (setup.outbound_factory)(node) {
                        Some(outbound) => {
                            if !Arc::ptr_eq(&snapshot.0, &setup.swappable.current().0) {
                                return true;
                            }
                            if !setup.swappable.set_if_current(
                                &snapshot,
                                outbound.clone(),
                                Some(index),
                            ) {
                                return true;
                            }
                            tracker.last_outbound = Some(outbound);
                            tracker.last_recovery = None;
                            let previous_node_key = tracker
                                .current
                                .replace(index)
                                .and_then(|i| setup.nodes.get(i))
                                .map(crate::config::dedup::node_fingerprint);
                            tracing::info!(
                                "health check: auto-switched to node index {} ({} ms)",
                                index,
                                ms
                            );
                            let _ = events_tx.send(Some(HealthEvent::AutoSwitched {
                                node_index: index,
                                node_name: node.name.clone(),
                                node_key: crate::config::dedup::node_fingerprint(node),
                                previous_node_key,
                                latency_ms: ms,
                            }));
                        }
                        None => {
                            let _ = events_tx.send(Some(HealthEvent::SwitchFailed {
                                reason: format!("failed to build outbound for '{}'", node.name),
                            }));
                        }
                    }
                }
                None => {
                    tracing::warn!(
                        "health check: failover found no reachable node within this round's probe budget"
                    );
                    let _ = events_tx.send(Some(HealthEvent::SwitchFailed {
                        reason: "no reachable node within this round's probe budget".to_string(),
                    }));
                }
            }
        }
    }
    true
}

async fn run(
    setup: HealthCheckSetup,
    mut shutdown_rx: watch::Receiver<bool>,
    events_tx: watch::Sender<Option<HealthEvent>>,
    mut tracker: FailureTracker,
) {
    let config = &setup.config;
    let interval_secs = config.interval_secs.clamp(5, 3600);

    tracing::info!(
        "health check started: startup burst {}×{}s then every {}s, {} consecutive failure(s) trigger recovery (auto_switch={})",
        STARTUP_BURST,
        STARTUP_GAP_SECS,
        interval_secs,
        tracker.threshold,
        config.auto_switch
    );

    // Startup burst: probe immediately, then once more after a short gap.
    // Catches a dead active_node within seconds of boot / TUN re-enable
    // instead of waiting a full interval_secs for the second sample.
    for i in 0..STARTUP_BURST {
        if i > 0 {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(STARTUP_GAP_SECS)) => {}
                _ = shutdown_rx.changed() => {
                    tracing::info!("health check stopped");
                    return;
                }
            }
        }
        if !probe_once(&setup, &mut tracker, &events_tx, &mut shutdown_rx).await {
            tracing::info!("health check stopped");
            return;
        }
    }

    let mut timer = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate first tick — the burst already covered "now".
    timer.tick().await;

    loop {
        tokio::select! {
            _ = timer.tick() => {}
            _ = shutdown_rx.changed() => break,
        }

        if !probe_once(&setup, &mut tracker, &events_tx, &mut shutdown_rx).await {
            break;
        }
    }

    tracing::info!("health check stopped");
}

fn eligible_candidates<'a>(nodes: &'a [Node], avoided: &Avoided) -> Vec<(usize, &'a Node)> {
    let now = tokio::time::Instant::now();
    let mut excluded = avoided.lock().unwrap();
    excluded.retain(|_, deadline| *deadline > now);
    let mut seen = std::collections::HashSet::new();
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            let key = crate::config::dedup::node_fingerprint(node);
            !excluded.contains_key(&key) && seen.insert(key)
        })
        .collect()
}

/// Even a previously working node competes on its current HTTPS result.
async fn find_replacement(nodes: &[Node], tracker: &mut FailureTracker) -> Option<(usize, u32)> {
    find_replacement_with(nodes, tracker, |node| async move {
        let outbound = create_outbound_unwarmed(&node).ok()?;
        https_health_probe(&outbound, CANDIDATE_TIMEOUT_SECS)
            .await
            .ok()
    })
    .await
}

async fn find_replacement_with<F, Fut>(
    nodes: &[Node],
    tracker: &mut FailureTracker,
    probe: F,
) -> Option<(usize, u32)>
where
    F: Fn(Node) -> Fut,
    Fut: std::future::Future<Output = Option<u32>> + Send + 'static,
{
    let mut set = tokio::task::JoinSet::new();
    let mut ordered = eligible_candidates(nodes, &tracker.avoided);
    // Historical latency affects probe order only. Compare fresh results below.
    ordered.sort_by_key(|(_, node)| node.latency_ms.unwrap_or(u32::MAX));
    if ordered.is_empty() {
        return None;
    }
    let count = ordered.len();
    ordered.rotate_left(tracker.candidate_cursor % count);
    let mut candidates = ordered.into_iter();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut best: Option<(usize, u32)> = None;
    loop {
        // Keep the number of live probes bounded, not just their socket IO.
        while set.len() < 4 {
            let Some((index, node)) = candidates.next() else {
                break;
            };
            // Advance when scheduled, including probes canceled by the round deadline.
            tracker.candidate_cursor = (tracker.candidate_cursor + 1) % count;
            let future = probe(node.clone());
            set.spawn(async move { future.await.map(|ms| (index, ms)) });
        }
        let result = tokio::select! {
            result = set.join_next() => result,
            _ = tokio::time::sleep_until(deadline) => { set.abort_all(); break; }
        };
        let Some(result) = result else {
            break;
        };
        if let Ok(Some((index, ms))) = result
            && best.is_none_or(|(best_index, best_ms)| (ms, index) < (best_ms, best_index))
        {
            best = Some((index, ms));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::ProxyProtocol;

    #[tokio::test(start_paused = true)]
    async fn transient_failure_is_confirmed_without_failover() {
        let mut calls = 0;
        let start = tokio::time::Instant::now();
        let result = confirm_probe(true, || {
            calls += 1;
            std::future::ready(if calls == 1 {
                Err(anyhow::anyhow!("transient"))
            } else {
                Ok(42)
            })
        })
        .await;
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 2);
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn successful_probe_does_not_add_delay_or_traffic() {
        let mut calls = 0;
        let start = tokio::time::Instant::now();
        assert_eq!(
            confirm_probe(true, || {
                calls += 1;
                std::future::ready(Ok(7))
            })
            .await
            .unwrap(),
            7
        );
        assert_eq!(calls, 1);
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn confirmed_failure_stays_failed() {
        let mut calls = 0;
        assert!(
            confirm_probe(true, || {
                calls += 1;
                std::future::ready(Err(anyhow::anyhow!("down")))
            })
            .await
            .is_err()
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn stale_failover_cannot_overwrite_manual_switch() {
        let old = SharedOutbound::direct();
        let live = SwappableOutbound::new(old.clone());
        let manual = SharedOutbound::direct();
        live.set(manual.clone());
        assert!(!live.set_if_current(&old, SharedOutbound::direct(), Some(3)));
        assert!(Arc::ptr_eq(&manual.0, &live.current().0));
        assert_eq!(live.failover_index(), None);
        assert!(live.set_if_current(&manual, old.clone(), Some(1)));
        assert_eq!(live.failover_index(), Some(1));
        assert!(Arc::ptr_eq(&old.0, &live.current().0));
        assert!(live.set_if_current(&old, SharedOutbound::direct(), None));
        assert_eq!(
            live.failover_index(),
            Some(1),
            "recovery must preserve the pending selection"
        );
        live.set(manual);
        assert_eq!(live.failover_index(), None);
    }

    #[test]
    fn failure_tracker_triggers_at_threshold() {
        let mut tracker = FailureTracker::new(2);
        assert!(!tracker.record_failure());
        assert!(tracker.record_failure());
        tracker.reset();
        assert!(!tracker.record_failure());
        tracker.record_success();
        assert!(!tracker.record_failure());
    }

    #[test]
    fn failure_tracker_threshold_is_at_least_one() {
        let mut tracker = FailureTracker::new(0);
        assert!(tracker.record_failure());
    }

    fn dead_node(name: &str) -> Node {
        Node {
            name: name.to_string(),
            // 127.0.0.1:1 refuses connections immediately — deterministic
            // "unreachable" without relying on external network.
            server: "127.0.0.1".to_string(),
            port: 1,
            protocol: ProxyProtocol::Shadowsocks {
                cipher: "aes-256-gcm".to_string(),
                password: "x".to_string(),
                udp: false,
                shadow_tls: None,
            },
            transport: None,
            latency_ms: None,
            tags: vec![],
            extra: Default::default(),
        }
    }

    #[test]
    fn candidate_filter_excludes_failed_aliases_and_deduplicates() {
        let a = dead_node("a");
        let alias = dead_node("alias");
        let mut b = dead_node("b");
        b.port = 2;
        let nodes = vec![a, alias, b];
        let avoided = Avoided::default();
        assert_eq!(eligible_candidates(&nodes, &avoided).len(), 2);
        avoided.lock().unwrap().insert(
            crate::node_fingerprint(&nodes[0]),
            tokio::time::Instant::now() + std::time::Duration::from_secs(120),
        );
        let candidates = eligible_candidates(&nodes, &avoided);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, 2);
    }

    #[tokio::test]
    async fn find_replacement_returns_none_when_all_unreachable() {
        let nodes = vec![dead_node("a"), dead_node("b")];
        assert_eq!(
            find_replacement(&nodes, &mut FailureTracker::new(2)).await,
            None
        );
    }

    fn distinct_nodes(count: u16) -> Vec<Node> {
        (0..count)
            .map(|i| {
                let mut node = dead_node(&i.to_string());
                node.port = i + 1;
                node
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn quarantine_keeps_original_deadline_across_a_catalog_reorder() {
        use std::time::Duration;
        let mut nodes = distinct_nodes(2);
        let old = FailureTracker::new(1);
        old.avoided.lock().unwrap().insert(
            crate::node_fingerprint(&nodes[0]),
            tokio::time::Instant::now() + Duration::from_secs(120),
        );
        tokio::time::advance(Duration::from_secs(60)).await;
        nodes.swap(0, 1);
        let renewed = FailureTracker {
            avoided: old.avoided.clone(),
            ..FailureTracker::new(2)
        };
        drop(old);
        let now = eligible_candidates(&nodes, &renewed.avoided);
        assert_eq!(now.len(), 1);
        assert_eq!(now[0].1.port, 2);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(eligible_candidates(&nodes, &renewed.avoided).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn fastest_live_candidate_wins_even_when_tested_last() {
        let mut nodes = distinct_nodes(7);
        nodes[1].latency_ms = Some(1);
        nodes[6].latency_ms = Some(999);
        let mut tracker = FailureTracker::new(2);
        tracker.avoided.lock().unwrap().insert(
            crate::node_fingerprint(&nodes[0]),
            tokio::time::Instant::now() + std::time::Duration::from_secs(120),
        );
        let winner = find_replacement_with(&nodes, &mut tracker, |node| async move {
            assert_ne!(node.name, "0");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            match node.name.as_str() {
                "1" => Some(120),
                "6" => Some(15),
                _ => None,
            }
        })
        .await;
        assert_eq!(winner, Some((6, 15)));
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_rounds_eventually_reach_candidates_after_silent_prefix() {
        let nodes = distinct_nodes(12);
        let mut tracker = FailureTracker::new(2);
        let probe = |node: Node| async move {
            if node.name == "8" {
                Some(10)
            } else {
                std::future::pending::<Option<u32>>().await
            }
        };
        assert_eq!(
            find_replacement_with(&nodes, &mut tracker, probe).await,
            None
        );
        assert_eq!(tracker.candidate_cursor, 4);
        assert_eq!(
            find_replacement_with(&nodes, &mut tracker, probe).await,
            None
        );
        assert_eq!(tracker.candidate_cursor, 8);
        assert_eq!(
            find_replacement_with(&nodes, &mut tracker, probe).await,
            Some((8, 10))
        );
    }

    #[tokio::test]
    async fn monitor_stops_cleanly() {
        let setup = HealthCheckSetup {
            config: HealthCheckConfig {
                enabled: true,
                interval_secs: 3600,
                failure_threshold: 2,
                auto_switch: true,
            },
            nodes: vec![],
            active_node: None,
            swappable: Arc::new(SwappableOutbound::new(SharedOutbound::direct())),
            outbound_factory: Arc::new(|_| None),
        };
        let (events_tx, _) = watch::channel(None);
        let mut monitor = HealthMonitor::spawn(setup, events_tx);
        monitor.stop().await;
        // Second stop is a no-op; drop must not panic either.
        monitor.stop().await;
    }

    fn silent_setup(direct: bool) -> HealthCheckSetup {
        use crate::proxy::connector::{BoxProxyStream, Outbound};

        struct SilentTunnel(bool);
        impl Outbound for SilentTunnel {
            fn connect(
                &self,
                _host: &str,
                _port: u16,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<BoxProxyStream>> + Send + '_>,
            > {
                Box::pin(async {
                    let (client, mut peer) = tokio::io::duplex(1024);
                    tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut peer, &mut tokio::io::sink()).await;
                    });
                    Ok(Box::new(client) as BoxProxyStream)
                })
            }

            fn name(&self) -> &str {
                "silent tunnel"
            }

            fn is_direct(&self) -> bool {
                self.0
            }
        }

        HealthCheckSetup {
            config: HealthCheckConfig {
                enabled: true,
                interval_secs: 60,
                failure_threshold: 1,
                auto_switch: true,
            },
            nodes: vec![],
            active_node: None,
            swappable: Arc::new(SwappableOutbound::new(SharedOutbound(Arc::new(
                SilentTunnel(direct),
            )))),
            outbound_factory: Arc::new(|_| None),
        }
    }

    fn hy2_setup(auto_switch: bool) -> (HealthCheckSetup, FailureTracker) {
        let node = crate::parse_proxy_uri("hy2://fixture@192.0.2.10:443#pinned").unwrap();
        let active = create_outbound_unwarmed(&node).unwrap();
        let live = Arc::new(SwappableOutbound::new(active));
        let setup = HealthCheckSetup::for_live_proxy(
            HealthCheckConfig {
                enabled: true,
                interval_secs: 5,
                failure_threshold: 2,
                auto_switch,
            },
            vec![node, dead_node("other")],
            Some(0),
            live,
        );
        let mut tracker = FailureTracker::new(setup.config.failure_threshold);
        tracker.current = setup.active_node;
        (setup, tracker)
    }

    #[tokio::test(start_paused = true)]
    async fn hy2_recovery_publishes_only_the_verified_session_and_preserves_rules() {
        use crate::proxy::routing::RoutingOutbound;
        for auto_switch in [false, true] {
            let (setup, mut tracker) = hy2_setup(auto_switch);
            let old = setup.swappable.current();
            let router = Arc::new(crate::router::Router::new(Default::default()));
            let routed =
                SharedOutbound(Arc::new(RoutingOutbound::new(router.clone(), old.clone())));
            setup.swappable.set(routed.clone());
            let verified = std::cell::OnceCell::new();
            let probe = |out: SharedOutbound| {
                std::future::ready(if Arc::ptr_eq(&out.0, &old.0) {
                    Err(anyhow::anyhow!("stale session"))
                } else {
                    assert_eq!(out.0.name(), "hysteria2");
                    assert!(verified.set(out).is_ok());
                    Ok(41)
                })
            };
            let (tx, rx) = watch::channel(None);
            let (_stop, mut shutdown) = watch::channel(false);
            assert!(probe_once_with(&setup, &mut tracker, &tx, &mut shutdown, probe).await);
            assert!(verified.get().is_none());
            assert!(Arc::ptr_eq(&setup.swappable.current().0, &routed.0));
            assert!(probe_once_with(&setup, &mut tracker, &tx, &mut shutdown, probe).await);
            let current = setup.swappable.current();
            assert!(Arc::ptr_eq(&current.0.routing_policy().unwrap(), &router));
            assert!(Arc::ptr_eq(
                &current.0.default_proxy().unwrap().0,
                &verified.get().unwrap().0
            ));
            assert_eq!(setup.swappable.failover_index(), None);
            assert_eq!(tracker.current, Some(0));
            assert_eq!(tracker.consecutive, 0);
            assert!(tracker.avoided.lock().unwrap().is_empty());
            assert_eq!(*rx.borrow(), Some(HealthEvent::ProbeOk { latency_ms: 41 }));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hy2_recovery_bounds_attempts_and_keeps_failed_probes_visible() {
        let (setup, mut tracker) = hy2_setup(false);
        let original = setup.swappable.current();
        let attempts = std::cell::Cell::new(0);
        let probe = |out: SharedOutbound| {
            let fresh = !Arc::ptr_eq(&original.0, &out.0);
            if fresh {
                attempts.set(attempts.get() + 1);
            }
            async move {
                if fresh {
                    std::future::pending::<()>().await;
                }
                anyhow::bail!("unreachable")
            }
        };
        let (tx, rx) = watch::channel(None);
        let (_stop, mut shutdown) = watch::channel(false);
        let start = tokio::time::Instant::now();
        for _ in 0..3 {
            assert!(probe_once_with(&setup, &mut tracker, &tx, &mut shutdown, probe).await);
        }
        assert_eq!(attempts.get(), 1);
        assert_eq!(start.elapsed(), RECOVERY_BUDGET);
        assert!(matches!(
            *rx.borrow(),
            Some(HealthEvent::ProbeFailed {
                consecutive_failures: 3,
                ..
            })
        ));
        tokio::time::advance(RECOVERY_COOLDOWN).await;
        assert!(probe_once_with(&setup, &mut tracker, &tx, &mut shutdown, probe).await);
        assert_eq!(attempts.get(), 2);
        assert!(Arc::ptr_eq(&original.0, &setup.swappable.current().0));
        assert!(tracker.avoided.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn manual_selection_wins_over_pending_hy2_recovery() {
        let (setup, mut tracker) = hy2_setup(false);
        tracker.record_failure();
        let original = setup.swappable.current();
        let manual = SharedOutbound::direct();
        let probe = |out: SharedOutbound| {
            std::future::ready(if Arc::ptr_eq(&out.0, &original.0) {
                Err(anyhow::anyhow!("stale session"))
            } else {
                setup.swappable.set(manual.clone());
                Ok(7)
            })
        };
        let (tx, rx) = watch::channel(None);
        let (_stop, mut shutdown) = watch::channel(false);
        assert!(probe_once_with(&setup, &mut tracker, &tx, &mut shutdown, probe).await);
        assert!(Arc::ptr_eq(&manual.0, &setup.swappable.current().0));
        assert!(!matches!(*rx.borrow(), Some(HealthEvent::ProbeOk { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn monitoring_only_and_direct_mode_keep_selection_after_repeated_failures() {
        for (direct, auto_switch) in [(false, false), (true, true)] {
            let mut setup = silent_setup(direct);
            setup.config.auto_switch = auto_switch;
            setup.nodes = distinct_nodes(2);
            let original = setup.swappable.current();
            let (events_tx, events_rx) = watch::channel(None);
            let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
            let mut tracker = FailureTracker::new(1);
            tracker.current = Some(0);
            for expected in 1..=3 {
                assert!(probe_once(&setup, &mut tracker, &events_tx, &mut shutdown_rx).await);
                assert!(
                    matches!(&*events_rx.borrow(), Some(HealthEvent::ProbeFailed {consecutive_failures, ..}) if *consecutive_failures == expected)
                );
                assert!(tracker.avoided.lock().unwrap().is_empty());
                assert!(Arc::ptr_eq(&original.0, &setup.swappable.current().0));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_tunnel_triggers_failover_instead_of_reporting_healthy() {
        let setup = silent_setup(false);
        let (events_tx, mut events_rx) = watch::channel(None);
        let mut monitor = HealthMonitor::spawn(setup, events_tx);
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                events_rx.changed().await.unwrap();
                let event = events_rx.borrow().clone();
                assert!(!matches!(event, Some(HealthEvent::ProbeOk { .. })));
                if matches!(event, Some(HealthEvent::SwitchFailed { .. })) {
                    break;
                }
            }
        })
        .await
        .expect("a silent tunnel must reach failover within the probe deadline");
        monitor.stop().await;
    }

    /// Regression: restarting the monitor (config reload) must NOT strand
    /// existing subscribers. Events emitted by the replacement monitor have
    /// to arrive on the same channel the pre-restart subscriber holds —
    /// this is what keeps sockrocket_health.json updating after a reload.
    #[tokio::test]
    async fn subscribers_survive_monitor_restart() {
        let make_setup = || HealthCheckSetup {
            config: HealthCheckConfig {
                enabled: true,
                interval_secs: 5,
                failure_threshold: 2,
                auto_switch: false,
            },
            nodes: vec![],
            active_node: None,
            swappable: Arc::new(SwappableOutbound::new(SharedOutbound::direct())),
            outbound_factory: Arc::new(|_| None),
        };
        let (events_tx, mut events_rx) = watch::channel(None);
        let mut monitor = HealthMonitor::spawn(make_setup(), events_tx.clone());
        monitor.stop().await;
        let _monitor2 = HealthMonitor::spawn(make_setup(), events_tx);

        let event = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                events_rx.changed().await.ok()?;
                if events_rx.borrow().is_some() {
                    return Some(());
                }
            }
        })
        .await;
        assert!(
            event.ok().flatten().is_some(),
            "subscriber must keep receiving events after a monitor restart"
        );
    }
}
