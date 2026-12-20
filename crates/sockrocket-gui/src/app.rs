use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::{Icon, Sizable as _, Size as ComponentSize};
use sockrocket_gui::desktop_connection::Listeners;
use sockrocket_gui::i18n::t;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
mod connection;
pub(crate) use connection::finish_system_proxy_changes;

use crate::log_buffer::SharedLogBuffer;
use crate::theme::*;

// Keyboard shortcut actions
actions!(
    sockrocket,
    [
        Quit,
        ToggleProxy,
        SwitchToHome,
        SwitchToNodes,
        SwitchToConfig,
        SwitchToGroups,
        SwitchToConnections,
        SwitchToRules,
        SwitchToLogs,
        SwitchToSettings,
        TestAllLatency,
        CycleProxyMode,
        OpenCommandPalette,
        CloseCommandPalette,
        PaletteUp,
        PaletteDown,
    ]
);
use sockrocket_core::config::dedup::refreshed_node_index;
use sockrocket_core::config::group::is_proxy_target;
use sockrocket_core::config::model::{
    AppConfig, GroupType, HealthCheckConfig, Node, ProxyGroupConfig, ProxyProtocol, RemoteRuleList,
    RoutingRule, Subscription, TransportConfig, TransportType,
};
use sockrocket_core::config::rule_groups::save_rule_group_edits;
use sockrocket_core::config::storage::{SubscriptionRefreshSnapshot, node_catalog_identity};
use sockrocket_core::config::subscription::fetch_subscription_report_with;
use sockrocket_core::proxy::ProxyStats;
use sockrocket_core::{
    BatchConflict, BatchMergeStats, ConfigWatchEvent, ConfigWatchHandle, ConfigWatcher,
    DEFAULT_SHARE_PORT, HealthCheckSetup, HealthEvent, Outbound, ProbeResult, ProxyMode,
    ProxyService, Router, RoutingOutbound, ShareServer, SharedOutbound, SharedShareState,
    SubscriptionFormat, SwappableOutbound, TunProxy, assign_group_outlet, config_content_hash,
    create_outbound, dedup_nodes, fallback_pick, format_rule_clash_line, format_rules_export,
    generate_token, get_system_proxy as get_os_proxy, local_lan_ip, make_typed_rule,
    merge_batch_rules, new_shared_state, node_fingerprint, normalize_node_names,
    parse_batch_rules_in_group, resolve_members, resolve_to_ips, rule_scene_by_id, same_rule_group,
    setup_tun_routes, start_share_server, system_proxy_supported, uniquify_node_names,
    url_test_pick,
};
use sockrocket_gui::desktop_rules::{conflicting_final_groups, conflicting_rule};

/// Main application state
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleMenu {
    Type,
    Target,
}

pub struct AppState {
    pub(crate) active_view: ActiveView,

    // Proxy state
    pub(crate) proxy_running: bool,
    pub(crate) proxy_verified: bool,
    pub(crate) proxy_verifying: bool,
    pub(crate) live_listeners: Option<Listeners>,
    pub(crate) proxy_stopping: bool,
    reconnect_pending: bool,
    validation_revision: u64,
    pub(crate) auto_system_proxy: bool,
    pub(crate) resume_on_launch: bool,
    pub(crate) system_proxy_pending: bool,
    tun_requested: bool,
    pub(crate) elevation_pending: bool,
    pub(crate) lan_qr_visible: bool,
    pub(crate) proxy_status: String,
    pub(crate) proxy_validation_status: String,
    pub(crate) proxy_session_id: u64,

    // Proxy routing mode
    pub(crate) proxy_mode: ProxyMode,

    // Node management
    pub(crate) nodes: Vec<Node>,
    pub(crate) selected_node: Option<usize>,
    pub(crate) active_proxy_node: Option<usize>,

    // Input states
    pub(crate) import_url_input: Entity<InputState>,
    pub(crate) listen_addr_input: Entity<InputState>,
    pub(crate) socks_port_input: Entity<InputState>,
    pub(crate) http_port_input: Entity<InputState>,

    // Import status
    pub(crate) import_status: String,
    pub(crate) settings_status: String,
    persistence_error: Option<String>,
    /// When false, exit must not replace an unreadable config with defaults.
    pub(crate) persist_on_exit: bool,
    pub(crate) local_import_pending: bool,
    /// Direct download URL from the last successful update check (if any).
    pub(crate) update_download_url: Option<String>,
    pub(crate) rules_status: String,

    // Settings (applied values)
    pub(crate) listen_addr: String,
    listeners: Vec<sockrocket_core::config::listeners::ListenerConfig>,
    pub(crate) socks_port: u16,
    pub(crate) http_port: u16,
    pub(crate) dns: Option<sockrocket_core::config::dns::DnsSettings>,
    pub(crate) ipv6_mode: sockrocket_core::config::dns::Ipv6Mode,
    pub(crate) tun_mtu: Option<u16>,
    pub(crate) dns_direct_input: Entity<InputState>,
    pub(crate) dns_proxy_input: Entity<InputState>,
    pub(crate) dns_bootstrap_input: Entity<InputState>,
    pub(crate) dns_draft: sockrocket_core::config::dns::DnsSettings,
    pub(crate) dns_form_baseline: sockrocket_core::config::dns::DnsSettings,
    pub(crate) system_proxy_enabled: bool,
    pub(crate) system_proxy_status: String,
    pub(crate) system_proxy_managed_by_app: bool,

    // Proxy stats
    pub(crate) proxy_stats: Option<ProxyStats>,
    /// Snapshot for computing bandwidth speed: (bytes_up, bytes_down, instant)
    pub(crate) prev_bandwidth_snapshot: Option<(u64, u64, std::time::Instant)>,
    /// Computed upload speed in bytes/sec
    pub(crate) upload_speed_bps: f64,
    /// Computed download speed in bytes/sec
    pub(crate) download_speed_bps: f64,
    /// Ring buffer of recent upload speeds (bytes/sec), sampled ~1/s; last 60 samples
    pub(crate) upload_history: std::collections::VecDeque<f64>,
    /// Ring buffer of recent download speeds (bytes/sec), sampled ~1/s; last 60 samples
    pub(crate) download_history: std::collections::VecDeque<f64>,

    // Tokio runtime handle
    pub(crate) tokio_handle: tokio::runtime::Handle,

    // Proxy shutdown
    pub(crate) proxy_stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    proxy_health_tx: Option<tokio::sync::mpsc::UnboundedSender<Option<HealthCheckSetup>>>,
    /// Cancels in-flight proxy reachability validation immediately on disconnect.
    validation_task: Option<tokio::task::AbortHandle>,
    /// Swappable layer in front of the active outbound: health-check failover
    /// and config hot-reload swap the inner connector without rebinding ports.
    pub(crate) proxy_swappable: Option<std::sync::Arc<SwappableOutbound>>,
    /// Outbound wrapper handed to the running TUN proxy.
    ///
    /// TUN is meant to be a *mode*: once it is on, switching nodes should keep
    /// it on. Wrapping the outbound in a swappable lets a node change call
    /// `set()` so new connections use the new node immediately — instead of
    /// tearing the TUN device down and rebuilding it (which dropped the default
    /// route and briefly blackholed traffic on every switch).
    pub(crate) tun_swappable: Option<std::sync::Arc<SwappableOutbound>>,

    // Node health check (settings from config; runtime status from monitor)
    pub(crate) health_check: HealthCheckConfig,
    pub(crate) health_status: String,

    // Config file hot-reload (watches our own gui-state.yaml; self-saves are
    // suppressed via content hashing)
    pub(crate) config_watch: Option<ConfigWatchHandle>,

    // TUN mode
    pub(crate) tun_enabled: bool,
    /// True between start_tun() spawning the task and tun_enabled being set.
    /// Guards against a second start_tun() call racing during the 15 s startup.
    pub(crate) tun_starting: bool,
    pub(crate) tun_status: String,
    tun_stop_tx: Option<tokio::sync::watch::Sender<()>>,

    // Rules management
    pub(crate) rules: Vec<RoutingRule>,
    router_rules: Vec<(usize, RoutingRule)>,
    // Only Merlin downloads these lists. Preserve their ownership in shared configs.
    remote_rules: Vec<RemoteRuleList>,
    explicit_group_bindings: bool,
    builtin_route: sockrocket_core::config::model::BuiltinRoute,
    paused_device_sources: sockrocket_core::config::model::PausedDeviceSources,
    device_rule_groups: Vec<sockrocket_core::config::model::DeviceRuleGroup>,
    pub(crate) rule_group_input: Entity<InputState>,
    pub(crate) rule_pattern_input: Entity<InputState>,
    pub(crate) rule_priority_input: Entity<InputState>,
    /// Multi-line paste buffer for bulk rule types (domain / CIDR).
    pub(crate) rule_batch_input: Entity<InputState>,
    /// When true, show the optional bulk-paste panel.
    pub(crate) rules_show_batch: bool,
    /// Bulk duplicate policy: false = skip, true = replace.
    pub(crate) rule_batch_replace: bool,
    /// Collapsed group names in the Rules list (empty string = ungrouped).
    pub(crate) rules_collapsed_groups: std::collections::HashSet<String>,
    /// Filters rules shown inside groups (pattern / type / target / group).
    pub(crate) rule_filter_input: Entity<InputState>,
    /// Group whose inline add row is open. `None` hides it.
    pub(crate) adding_rule_group: Option<String>,
    /// Which rule dropdown is open in the add/edit row.
    pub(crate) rule_menu: Option<RuleMenu>,
    /// Display group whose exit menu is open.
    pub(crate) rule_outlet_open: Option<String>,
    /// Toolbar expands the new-group name field.
    pub(crate) rules_new_group_open: bool,
    pub(crate) rules_manage_open: bool,
    pub(crate) rules_presets_open: bool,
    /// Group currently open in batch text edit (one rule per line).
    pub(crate) batch_edit_group: Option<String>,
    /// Group / pattern field focus — drives “committed” tint when blurred with text.
    pub(crate) rule_group_focused: bool,
    pub(crate) rule_pattern_focused: bool,
    // Selected values for type/target button groups
    pub(crate) rule_type_sel: String,
    pub(crate) rule_target_sel: String,

    // Node search filter
    pub(crate) node_filter: String,
    pub(crate) node_filter_input: Entity<InputState>,
    // Protocol chip filter — None means "All", Some("ss") etc. restricts to one protocol
    pub(crate) protocol_filter: Option<&'static str>,
    // Tag filter — None means show all nodes, Some(tag) restricts to nodes with that tag
    pub(crate) tag_filter: Option<String>,
    // Input for adding a tag to the selected node
    pub(crate) node_tag_input: Entity<InputState>,

    // Batch-selected node indices (for delete/share operations)
    pub(crate) selected_node_indices: std::collections::HashSet<usize>,

    // Nodes currently being latency-tested
    pub(crate) latency_testing: std::collections::HashSet<usize>,
    probe_generation: u64,
    // Nodes whose most recent latency test completed with a failure
    pub(crate) latency_failed: std::collections::HashSet<usize>,
    // Failure category of each failed probe — drives the "Unreachable" reason
    // (timeout / server unreachable / TLS handshake failed / protocol error) shown in rows and panels.
    pub(crate) latency_fail_reason:
        std::collections::HashMap<usize, sockrocket_core::ProbeFailureKind>,
    // Bumped whenever the node list or any latency value changes, so the
    // Nodes page can cache its filtered+sorted index list across repaints
    // (latency batch tests otherwise re-run the whole filter/sort per frame).
    pub(crate) nodes_generation: u64,
    pub(crate) nodes_content_generation: u64,
    pub(crate) node_list_cache: sockrocket_gui::node_list::NodeListCache,
    // Semaphore to cap concurrent latency tests and avoid network saturation
    pub(crate) latency_semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    // Debounce flag: a persist task is already scheduled (avoid 50+ writes during batch test)
    pub(crate) pending_persist: bool,
    persistence_waiting: bool,
    // Batch test tracking: count of batch-initiated tests still in-flight
    pub(crate) pending_latency_batch: usize,
    // When true, automatically switch to the fastest node after a batch test completes
    pub(crate) auto_select_best: bool,
    // When set, the batch-completion auto-pick is restricted to these node
    // indices (group "Test Now"); None means consider all nodes.
    pub(crate) auto_select_scope: Option<Vec<usize>>,

    // Saved subscriptions (URL + metadata) for auto-refresh
    pub(crate) subscriptions: Vec<Subscription>,
    // Indices of subscriptions currently being refreshed (shows spinner)
    pub(crate) refreshing_subscriptions: std::collections::HashSet<String>,
    /// Inline rename for a subscription on the Config list.
    pub(crate) sub_rename_input: Entity<InputState>,
    pub(crate) editing_sub_index: Option<usize>,

    // Manual node URI input
    pub(crate) node_uri_input: Entity<InputState>,

    // Inline node rename
    pub(crate) node_rename_input: Entity<InputState>,
    pub(crate) editing_node_index: Option<usize>,

    // Rule editing. `editing_group` is the original group name while the form
    // replaces that whole group (empty string = the ungrouped bucket).
    pub(crate) editing_rule_index: Option<usize>,
    pub(crate) editing_group: Option<String>,

    // Export & LAN share panel (Nodes page)
    pub(crate) show_share_panel: bool,
    pub(crate) export_format: SubscriptionFormat,
    pub(crate) export_status: String,
    pub(crate) export_saved_path: Option<PathBuf>,
    // One-shot status for node list actions (dedup, ...)
    pub(crate) nodes_action_status: String,
    // Node index whose share-URI QR code is expanded in the detail panel
    pub(crate) qr_expanded_node: Option<usize>,

    // LAN subscription share server
    pub(crate) lan_share_on: bool,
    lan_share_starting: bool,
    pub(crate) lan_share_scope: std::collections::HashSet<(String, String)>,
    pub(crate) lan_share_token: String,
    pub(crate) lan_share_port_input: Entity<InputState>,
    pub(crate) lan_share_format: SubscriptionFormat,
    pub(crate) lan_share_status: String,
    pub(crate) lan_ip: Option<std::net::IpAddr>,
    pub(crate) share_state: SharedShareState,
    pub(crate) share_server: Option<ShareServer>,

    // Config view active tab
    pub(crate) config_tab: ConfigTab,

    // Settings view active category
    #[allow(dead_code)] // wired for settings sidebar; Phase-1 UI is single-page
    pub(crate) settings_category: SettingsCategory,

    // Log viewer
    pub(crate) log_buffer: SharedLogBuffer,
    pub(crate) log_level_filter: tracing::Level,
    pub(crate) log_filter: String,
    pub(crate) log_filter_input: Entity<InputState>,

    // Command palette (Ctrl+K)
    pub(crate) palette_open: bool,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) palette_index: usize,
    /// Keeps input-event subscriptions alive.
    pub(crate) _subscriptions: Vec<gpui::Subscription>,

    // Proxy groups (user-defined, persisted in gui-state.yaml; members are
    // node fingerprints — see views/groups.rs)
    pub(crate) groups: Vec<ProxyGroupConfig>,
    // Groups page UI state: creation row (name input + type chips), inline
    // rename, per-group "Add Nodes" expander, delete confirm arming.
    pub(crate) group_name_input: Entity<InputState>,
    pub(crate) group_type_sel: GroupType,
    pub(crate) group_rename_input: Entity<InputState>,
    pub(crate) editing_group_index: Option<usize>,
    pub(crate) group_add_open: Option<usize>,
    pub(crate) group_delete_armed: Option<usize>,
    /// Group whose "Test Now" latency batch is in-flight; when the batch
    /// drains, the pick is computed via url_test_pick / fallback_pick
    /// (see finish_group_test) instead of the global min-latency rule.
    pub(crate) group_test_pending: Option<usize>,

    // Rule tester (Rules page). Held so the InputState Entity stays alive;
    // live re-eval is driven by the subscription, not field reads.
    #[allow(dead_code)]
    pub(crate) rule_tester_input: Entity<InputState>,

    // Uptime tracking for the dashboard stat card
    pub(crate) connected_since: Option<std::time::Instant>,

    // Connections page protocol filter
    pub(crate) conn_filter: ConnFilter,
}

/// Connections page protocol filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnFilter {
    All,
    Socks5,
    Http,
    Tun,
    Active,
}

impl ConnFilter {
    pub(crate) fn label(self) -> &'static str {
        match self {
            ConnFilter::All => "All",
            ConnFilter::Socks5 => "SOCKS5",
            ConnFilter::Http => "HTTP",
            ConnFilter::Tun => "TUN",
            ConnFilter::Active => "Active",
        }
    }

    pub(crate) fn matches(self, proto: &str) -> bool {
        match self {
            ConnFilter::All => true,
            ConnFilter::Socks5 => proto.eq_ignore_ascii_case("socks5"),
            ConnFilter::Http => proto.eq_ignore_ascii_case("http"),
            ConnFilter::Tun => proto.starts_with("TUN "),
            ConnFilter::Active => true,
        }
    }
}

/// One entry in the command palette result list.
#[derive(Debug, Clone)]
pub(crate) struct PaletteItem {
    pub kind: &'static str,
    pub label: String,
    pub hint: String,
    pub target: PaletteTarget,
}

#[derive(Debug, Clone)]
pub(crate) enum PaletteTarget {
    View(ActiveView),
    ToggleProxy,
    ToggleSystemProxy,
    ToggleTun,
    TestAll,
    TestAllBest,
    UseNode(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActiveView {
    Home,
    Nodes,
    Groups,
    Connections,
    Config,
    Rules,
    Settings,
    Logs,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigTab {
    ImportSubscription,
    AddByUri,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // SystemProxy/About reserved for settings sections
pub enum SettingsCategory {
    ProxyConfig,
    SystemProxy,
    About,
}

pub(crate) fn current_system_proxy_state() -> (bool, String) {
    if !system_proxy_supported() {
        return (false, "Unsupported on this platform".to_string());
    }

    match get_os_proxy() {
        Ok(proxy) if proxy.enabled => (
            true,
            format!(
                "Enabled: {}:{} (bypass: {})",
                if proxy.host.parse::<std::net::Ipv6Addr>().is_ok() {
                    format!("[{}]", proxy.host)
                } else {
                    proxy.host
                },
                proxy.port,
                proxy.bypass
            ),
        ),
        Ok(_) => (false, "Disabled".to_string()),
        Err(err) => (false, format!("Error: {:#}", err)),
    }
}

/// Wrap a node outbound according to the proxy mode (rule routing / direct).
pub(crate) fn apply_proxy_mode(
    outbound: SharedOutbound,
    mode: &ProxyMode,
    ruleset: sockrocket_core::router::RuleSet,
    groups: &[ProxyGroupConfig],
    nodes: &[Node],
) -> SharedOutbound {
    match mode {
        ProxyMode::Global => outbound,
        ProxyMode::Rule => {
            let router = std::sync::Arc::new(
                Router::new(ruleset)
                    .with_geoip(std::sync::Arc::new(sockrocket_core::china_geoip_db())),
            );
            let routing = RoutingOutbound::new(router, outbound).with_groups(groups, nodes);
            SharedOutbound(std::sync::Arc::new(routing))
        }
        ProxyMode::Direct => SharedOutbound::direct(),
    }
}

impl AppState {
    fn desktop_dns_config(
        &self,
        settings: &sockrocket_core::config::dns::DnsSettings,
    ) -> anyhow::Result<sockrocket_core::DnsConfig> {
        settings.resolver_for_routing(
            &self.nodes,
            &self.proxy_mode,
            self.builtin_route,
            &self.rules,
            &self.device_rule_groups,
            self.explicit_group_bindings,
        )
    }

    fn desktop_ruleset(&self) -> sockrocket_core::router::RuleSet {
        let shared: Vec<_> = self
            .device_rule_groups
            .iter()
            .filter(|link| link.source.is_empty())
            .cloned()
            .collect();
        sockrocket_core::router::rule_mode_with_builtin(
            &self.rules,
            &shared,
            self.explicit_group_bindings,
            self.builtin_route,
        )
    }
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        tokio_handle: tokio::runtime::Handle,
        log_buffer: SharedLogBuffer,
        loaded: Option<AppConfig>,
    ) -> Self {
        let config_unavailable =
            loaded.is_none() && gui_state_path().is_some_and(|path| path.exists());
        let mut persisted = loaded.unwrap_or_else(|| {
            let default_config = AppConfig::default();
            // An unreadable existing config must never be replaced with defaults.
            if gui_state_path().is_some_and(|path| !path.exists()) {
                let _ = save_gui_state(&default_config, None);
            }
            default_config
        });
        let locale = sockrocket_gui::i18n::parse_locale(&persisted.locale);
        sockrocket_gui::i18n::set_locale(locale);
        // Startup cleanup of the persisted node list: URL-decode names, drop
        // cross-subscription fingerprint duplicates, and disambiguate display
        // names (names key group membership / selection restore, so they must
        // be unique). dedup shifts indices — remap active_node by fingerprint.
        let active_fp = persisted
            .active_node
            .and_then(|i| persisted.nodes.get(i))
            .map(node_fingerprint);
        let removed = dedup_nodes(&mut persisted.nodes);
        if removed > 0 {
            persisted.active_node = active_fp.and_then(|fp| {
                persisted
                    .nodes
                    .iter()
                    .position(|n| node_fingerprint(n) == fp)
            });
        }
        let renamed = uniquify_node_names(&mut persisted.nodes);
        if normalize_node_names(&mut persisted.nodes) || removed > 0 || renamed {
            let _ = save_gui_state(&persisted, None);
        }

        // Startup self-heal (a): a previous session that crashed or was killed
        // may have left the OS system proxy pointing at our (now dead) local
        // listeners, which breaks all browser traffic. Restore only what we
        // recorded.
        recover_stale_system_proxy(persisted.socks_port, persisted.http_port);
        // Startup self-heal (b): TUN route ownership is written beside the
        // config. A clean exit deletes it. If it is still here, the last
        // process died before cleanup — put the saved gateway back and drop
        // cached DNS answers. A journal owned by a process that is still
        // running is left alone.
        if let Some(path) = route_journal_path() {
            sockrocket_core::set_route_journal_path(path);
        }
        sockrocket_core::emergency_restore_routes();
        if persisted.tun_was_enabled
            && route_journal_path().is_some_and(|path| !path.exists())
            && let Err(error) = sockrocket_core::flush_system_dns_cache()
        {
            tracing::warn!("startup DNS cache flush failed: {error}");
        }
        let selected_node = persisted
            .active_node
            .filter(|index| *index < persisted.nodes.len());
        let import_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("https://example.com/subscribe?token=...")
        });
        let listen_addr_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value(persisted.listen_addr.clone())
        });
        let socks_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1080")
                .default_value(persisted.socks_port.to_string())
        });
        let http_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1087")
                .default_value(persisted.http_port.to_string())
        });
        let dns_draft = persisted.dns.clone().unwrap_or_default();
        let dns_direct_input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(2, 6)
                .default_value(dns_draft.direct_servers.join("\n"))
        });
        let dns_proxy_input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(2, 6)
                .default_value(dns_draft.proxy_servers.join("\n"))
        });
        let dns_bootstrap_input = cx.new(|cx| {
            InputState::new(window, cx).auto_grow(2, 4).default_value(
                dns_draft
                    .bootstrap_servers
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        });
        let rule_batch_input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(3, 20)
                .placeholder(sockrocket_gui::i18n::t("rules.ph.bulk.clash").to_string())
        });
        let rule_group_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t("rules.group.new")));
        let rule_pattern_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(sockrocket_gui::i18n::t("rules.ph.domain-suffix").to_string())
        });
        let rule_priority_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("0")
                .default_value("0")
        });
        let rule_filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(sockrocket_gui::i18n::t("rules.filter").to_string())
        });
        let node_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search nodes..."));
        let node_tag_input = cx.new(|cx| InputState::new(window, cx).placeholder("Add tag..."));
        let node_uri_input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(3, 8)
                .placeholder("Clash YAML · sing-box JSON · Shadowrocket · ss:// · vless:// · …")
        });
        let node_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New node name"));
        let log_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter logs..."));
        let palette_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t("palette.search")));
        let rule_tester_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. openai.com"));
        let lan_share_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(DEFAULT_SHARE_PORT.to_string())
                .default_value(DEFAULT_SHARE_PORT.to_string())
        });

        // Re-render the palette on every keystroke; Enter runs the selected match.
        let palette_sub = cx.subscribe(&palette_input, |this, _, event, cx| match event {
            InputEvent::Change => {
                this.palette_index = 0;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.run_palette_first(cx),
            _ => {}
        });
        // Rule tester re-evaluates live as the user types.
        let tester_sub = cx.subscribe(&rule_tester_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        // New-group field: Enter creates the group and opens its add row.
        let group_sub = cx.subscribe_in(
            &rule_group_input,
            window,
            |this, input, event, window, cx| match event {
                InputEvent::Focus => {
                    this.rule_group_focused = true;
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.rule_group_focused = false;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.rule_group_focused = false;
                    if !this.rules_new_group_open {
                        return;
                    }
                    let name = input.read(cx).value().trim().to_string();
                    if name.is_empty() {
                        this.rules_status =
                            sockrocket_gui::i18n::t("rules.status.group_name").into();
                        cx.notify();
                    } else {
                        this.begin_add_in_group(&name, window, cx);
                    }
                }
                InputEvent::Change => {
                    let _ = input;
                    cx.notify();
                }
            },
        );
        // Pattern (edit row): Enter saves.
        let pattern_sub = cx.subscribe_in(
            &rule_pattern_input,
            window,
            |this, _, event, window, cx| match event {
                InputEvent::Focus => {
                    this.rule_pattern_focused = true;
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.rule_pattern_focused = false;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.rule_pattern_focused = false;
                    this.add_rule(window, cx);
                }
                InputEvent::Change => cx.notify(),
            },
        );
        // Batch/add box: live filter of empty state; Cmd/Ctrl+Enter submits.
        let batch_sub =
            cx.subscribe_in(
                &rule_batch_input,
                window,
                |this, _, event, window, cx| match event {
                    InputEvent::PressEnter { secondary: true } => {
                        if this.batch_edit_group.is_some() {
                            this.save_batch_edit_group(window, cx);
                        } else {
                            this.add_rule(window, cx);
                        }
                    }
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        let node_search_sub = cx.subscribe(&node_filter_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let log_search_sub = cx.subscribe(&log_filter_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let url_sub = cx.subscribe(&import_url_input, |this, _, event, cx| match event {
            InputEvent::PressEnter { .. } => this.import_subscription(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let filter_sub = cx.subscribe(&rule_filter_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });

        // Groups page inputs: creation row (name + type) and inline rename.
        let group_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New group name"));
        let group_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New group name"));
        let sub_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Subscription name"));
        let sub_rename_sub = cx.subscribe(&sub_rename_input, |this, _, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.confirm_sub_rename(cx);
            }
        });

        let (rules, router_rules) = sockrocket_gui::desktop_rules::split(persisted.rules);
        let mut state = Self {
            active_view: ActiveView::Home,
            proxy_running: false,
            proxy_verified: false,
            proxy_verifying: false,
            live_listeners: None,
            proxy_stopping: false,
            reconnect_pending: false,
            validation_revision: 0,
            auto_system_proxy: persisted.auto_system_proxy,
            resume_on_launch: persisted.resume_on_launch,
            system_proxy_pending: false,
            tun_requested: false,
            elevation_pending: false,
            lan_qr_visible: false,
            proxy_status: "Disconnected".to_string(),
            proxy_validation_status: "Not validated".to_string(),
            proxy_session_id: 0,
            proxy_mode: persisted.proxy_mode.clone(),
            nodes: persisted.nodes.clone(),
            selected_node,
            active_proxy_node: None,
            import_url_input,
            listen_addr_input,
            socks_port_input,
            http_port_input,
            import_status: if config_unavailable {
                "✗ Saved configuration could not be read. Existing data has been preserved."
                    .to_string()
            } else if persisted.nodes.is_empty() {
                String::new()
            } else {
                format!("✓ Loaded {} saved nodes", persisted.nodes.len())
            },
            settings_status: String::new(),
            persistence_error: config_unavailable.then(|| {
                "Saved configuration is unavailable. Existing data has been preserved.".to_string()
            }),
            persist_on_exit: !config_unavailable,
            local_import_pending: false,
            update_download_url: None,
            rules_status: String::new(),
            listen_addr: persisted.listen_addr,
            listeners: persisted.listeners,
            socks_port: persisted.socks_port,
            http_port: persisted.http_port,
            dns: persisted.dns.clone(),
            ipv6_mode: persisted.ipv6_mode,
            tun_mtu: persisted.tun_mtu,
            dns_direct_input,
            dns_proxy_input,
            dns_bootstrap_input,
            dns_form_baseline: dns_draft.clone(),
            dns_draft,
            system_proxy_enabled: false,
            system_proxy_status: t("settings.os_proxy_pending").into(),
            system_proxy_managed_by_app: false,
            proxy_stats: None,
            prev_bandwidth_snapshot: None,
            upload_speed_bps: 0.0,
            download_speed_bps: 0.0,
            upload_history: std::collections::VecDeque::new(),
            download_history: std::collections::VecDeque::new(),
            tokio_handle,
            proxy_stop_tx: None,
            proxy_health_tx: None,
            validation_task: None,
            proxy_swappable: None,
            tun_swappable: None,
            health_check: persisted.health_check.clone(),
            health_status: String::new(),
            config_watch: None,
            tun_enabled: false,
            tun_starting: false,
            tun_status: "Disabled".to_string(),
            tun_stop_tx: None,
            rules,
            router_rules,
            explicit_group_bindings: persisted.explicit_group_bindings,
            builtin_route: persisted.builtin_route,
            paused_device_sources: persisted.paused_device_sources.clone(),
            device_rule_groups: persisted.device_rule_groups.clone(),
            remote_rules: persisted.remote_rules.clone(),
            rule_group_input,
            rule_pattern_input,
            rule_priority_input,
            rule_batch_input,
            rules_show_batch: false,
            rule_batch_replace: false,
            rules_collapsed_groups: std::collections::HashSet::new(),
            rule_filter_input,
            adding_rule_group: None,
            rule_menu: None,
            rule_outlet_open: None,
            rules_new_group_open: false,
            rules_manage_open: false,
            rules_presets_open: false,
            batch_edit_group: None,
            rule_group_focused: false,
            rule_pattern_focused: false,
            rule_type_sel: "domain-suffix".to_string(),
            rule_target_sel: "proxy".to_string(),
            node_filter: String::new(),
            node_filter_input,
            protocol_filter: None,
            tag_filter: None,
            node_tag_input,
            latency_testing: std::collections::HashSet::new(),
            probe_generation: 0,
            latency_failed: std::collections::HashSet::new(),
            latency_fail_reason: std::collections::HashMap::new(),
            nodes_generation: 0,
            nodes_content_generation: 0,
            node_list_cache: Default::default(),
            latency_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(16)),
            pending_persist: false,
            persistence_waiting: false,
            pending_latency_batch: 0,
            auto_select_best: false,
            auto_select_scope: None,
            selected_node_indices: std::collections::HashSet::new(),
            subscriptions: persisted.subscriptions.clone(),
            refreshing_subscriptions: std::collections::HashSet::new(),
            sub_rename_input,
            editing_sub_index: None,
            node_uri_input,
            node_rename_input,
            editing_node_index: None,
            editing_rule_index: None,
            editing_group: None,
            show_share_panel: false,
            export_format: SubscriptionFormat::V2ray,
            export_status: String::new(),
            export_saved_path: None,
            nodes_action_status: String::new(),
            qr_expanded_node: None,
            lan_share_on: false,
            lan_share_starting: false,
            lan_share_scope: Default::default(),
            lan_share_token: generate_token(),
            lan_share_port_input,
            lan_share_format: SubscriptionFormat::Clash,
            lan_share_status: String::new(),
            lan_ip: None,
            share_state: new_shared_state(Vec::new(), SubscriptionFormat::Clash),
            share_server: None,
            config_tab: ConfigTab::ImportSubscription,
            settings_category: SettingsCategory::ProxyConfig,
            log_buffer,
            log_level_filter: tracing::Level::INFO,
            log_filter: String::new(),
            log_filter_input,
            palette_open: false,
            palette_input,
            palette_index: 0,
            _subscriptions: vec![
                palette_sub,
                tester_sub,
                group_sub,
                pattern_sub,
                batch_sub,
                filter_sub,
                node_search_sub,
                log_search_sub,
                url_sub,
                sub_rename_sub,
            ],
            groups: persisted.groups.clone(),
            group_name_input,
            group_type_sel: GroupType::UrlTest,
            group_rename_input,
            editing_group_index: None,
            group_add_open: None,
            group_delete_armed: None,
            group_test_pending: None,
            rule_tester_input,
            connected_since: None,
            conn_filter: ConnFilter::All,
        };
        state.read_initial_proxy_status(cx);
        state.start_auto_refresh(cx);
        state.start_config_watch(cx);
        state.start_ui_heartbeat(cx);
        // Launched elevated (Windows UAC / macOS admin) with a pending TUN
        // request? Start proxy then TUN — the user already consented.
        let tun_admin_pending = std::env::args().any(|a| a == "--tun-admin-pending");
        if tun_admin_pending {
            state.tun_status = "Elevated — starting proxy + TUN…".to_string();
            state.auto_connect_on_startup(cx, true);
        } else if persisted.resume_on_launch
            && persisted.auto_connect
            && state.selected_node.is_some()
        {
            state.auto_connect_on_startup(cx, persisted.tun_was_enabled);
        }
        state
    }

    pub(crate) fn set_view(&mut self, view: ActiveView, cx: &mut Context<Self>) {
        if view != ActiveView::Nodes {
            self.lan_qr_visible = false;
            self.qr_expanded_node = None;
        }
        self.active_view = view;
        cx.notify();
    }

    // === UI heartbeat ===
    // 1s tick while the app is alive. Bandwidth is sampled on every tick (so
    // the status bar rates stay current no matter which page is open), but a
    // repaint is only requested on pages with live data — a 1 fps full rebuild
    // of static pages (Nodes/Rules/Settings/...) is pure waste.
    pub(crate) fn start_ui_heartbeat(&mut self, cx: &mut Context<Self>) {
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            loop {
                handle
                    .spawn(async {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    })
                    .await
                    .ok();
                let alive = weak
                    .update(cx, |this: &mut AppState, cx| {
                        this.sample_bandwidth();
                        if matches!(
                            this.active_view,
                            ActiveView::Home | ActiveView::Connections | ActiveView::Logs
                        ) || (this.active_view == ActiveView::Nodes
                            && !this.latency_testing.is_empty())
                        {
                            // The Nodes page repaints at 1 Hz while latency
                            // tests are in-flight so the "testing" indicator
                            // still pulses (cheaply) without a per-frame
                            // animation repaint storm.
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Sample proxy bandwidth counters into the speed readouts and the
    /// sparkline history ring buffers. Called once per UI heartbeat tick.
    /// (Previously computed inside render_home, which froze the status bar
    /// rates whenever another page was open.)
    pub(crate) fn sample_bandwidth(&mut self) {
        const HISTORY_LEN: usize = 60;
        let bytes_up = self
            .proxy_stats
            .as_ref()
            .map(|s| s.bytes_sent())
            .unwrap_or(0);
        let bytes_down = self
            .proxy_stats
            .as_ref()
            .map(|s| s.bytes_received())
            .unwrap_or(0);

        let now = std::time::Instant::now();
        if self.proxy_running {
            if let Some((prev_up, prev_down, prev_time)) = self.prev_bandwidth_snapshot {
                let dt = now.duration_since(prev_time).as_secs_f64();
                if dt >= 0.5 {
                    self.upload_speed_bps = (bytes_up.saturating_sub(prev_up)) as f64 / dt;
                    self.download_speed_bps = (bytes_down.saturating_sub(prev_down)) as f64 / dt;
                    self.prev_bandwidth_snapshot = Some((bytes_up, bytes_down, now));
                    // Push to history ring buffers
                    self.upload_history.push_back(self.upload_speed_bps);
                    self.download_history.push_back(self.download_speed_bps);
                    if self.upload_history.len() > HISTORY_LEN {
                        self.upload_history.pop_front();
                    }
                    if self.download_history.len() > HISTORY_LEN {
                        self.download_history.pop_front();
                    }
                }
            } else {
                self.prev_bandwidth_snapshot = Some((bytes_up, bytes_down, now));
            }
        } else {
            self.prev_bandwidth_snapshot = None;
            self.upload_speed_bps = 0.0;
            self.download_speed_bps = 0.0;
            // Drain history when proxy stops
            if !self.upload_history.is_empty() {
                self.upload_history.clear();
                self.download_history.clear();
            }
        }
    }

    // === Command palette (Ctrl+K) ===

    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.palette_index = 0;
        self.palette_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn close_palette(&mut self, cx: &mut Context<Self>) {
        if self.palette_open {
            self.palette_open = false;
            cx.notify();
        }
    }

    pub(crate) fn run_palette_item(&mut self, item: PaletteItem, cx: &mut Context<Self>) {
        self.palette_open = false;
        match item.target {
            PaletteTarget::View(view) => self.set_view(view, cx),
            PaletteTarget::ToggleProxy => self.toggle_proxy(cx),
            PaletteTarget::ToggleSystemProxy => {
                self.set_auto_system_proxy(!self.auto_system_proxy, cx)
            }
            PaletteTarget::ToggleTun => self.toggle_tun(cx),
            PaletteTarget::TestAll => {
                self.set_view(ActiveView::Nodes, cx);
                self.test_all_latency(cx);
            }
            PaletteTarget::TestAllBest => {
                self.set_view(ActiveView::Nodes, cx);
                self.test_all_and_select_best(cx);
            }
            PaletteTarget::UseNode(index) => self.use_node_by_index(index, cx),
        }
        cx.notify();
    }

    pub(crate) fn use_node_by_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.proxy_running {
            self.activate_node(index, cx);
        } else if index < self.nodes.len() {
            self.select_node(index, cx);
        }
    }

    // === Proxy groups (Groups page actions) ===
    //
    // Group members are node *fingerprints* (sockrocket_core::ProxyGroupConfig);
    // every mutation ends in schedule_persist() so gui-state.yaml stays in
    // sync. Fingerprints that no longer resolve to a node are skipped by
    // resolve_members() — they stay in config so a later subscription
    // refresh can resurrect them.

    /// Click a member chip: make that node the active outbound and record it
    /// as the group's current pick.
    pub(crate) fn group_use_member(
        &mut self,
        group_idx: usize,
        member_fp: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(node_idx) = self
            .nodes
            .iter()
            .position(|n| node_fingerprint(n) == member_fp)
        else {
            return;
        };
        if let Some(g) = self.groups.get_mut(group_idx) {
            if !g.members.iter().any(|fp| fp == member_fp) {
                return;
            }
            g.current = Some(member_fp.to_string());
        } else {
            return;
        }
        let _ = node_idx;
        self.refresh_live_catalog(cx);
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Create a group from the Groups page creation row (name input + type
    /// chips). Empty names are ignored.
    pub(crate) fn group_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.group_name_input.read(cx).value().trim().to_string();
        if !sockrocket_core::config::group::valid_group_name(&name)
            || self.groups.len() >= 64
            || self.groups.iter().any(|g| g.name == name)
        {
            return;
        }
        self.groups.push(ProxyGroupConfig {
            name,
            gtype: self.group_type_sel,
            members: Vec::new(),
            current: None,
        });
        self.group_name_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.schedule_persist(cx);
        cx.notify();
    }

    /// One-click template: a url-test group spanning every current node
    /// (replaces the old auto-generated AUTO-SELECT group).
    pub(crate) fn group_template_auto_select(&mut self, cx: &mut Context<Self>) {
        if self.nodes.is_empty() || self.nodes.len() > 256 || self.groups.len() >= 64 {
            return;
        }
        let members = self.nodes.iter().map(node_fingerprint).collect();
        if self.groups.iter().any(|g| g.name == "AUTO-SELECT") {
            return;
        }
        self.groups.push(ProxyGroupConfig {
            name: "AUTO-SELECT".to_string(),
            gtype: GroupType::UrlTest,
            members,
            current: None,
        });
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Delete a group (the Groups page gates this behind a two-step confirm).
    pub(crate) fn group_delete(&mut self, group_idx: usize, cx: &mut Context<Self>) {
        if group_idx >= self.groups.len() {
            return;
        }
        let target = format!("group:{}", self.groups[group_idx].name);
        if self
            .rules
            .iter()
            .chain(self.router_rules.iter().map(|(_, r)| r))
            .any(|r| r.target == target)
            || self.remote_rules.iter().any(|list| list.target == target)
            || self
                .device_rule_groups
                .iter()
                .any(|link| link.target == target)
        {
            self.proxy_status =
                "Group is referenced by routing rules; update those rules first".into();
            cx.notify();
            return;
        }
        self.groups.remove(group_idx);
        // Index-keyed UI state shifts after the removal: drop state pointing
        // at the deleted group, reindex state pointing past it.
        let shift = |slot: &mut Option<usize>| match *slot {
            Some(i) if i == group_idx => *slot = None,
            Some(i) if i > group_idx => *slot = Some(i - 1),
            _ => {}
        };
        shift(&mut self.editing_group_index);
        shift(&mut self.group_add_open);
        shift(&mut self.group_delete_armed);
        // An in-flight "Test Now" batch for a later group keeps its probes;
        // only the pending group-aware pick is reindexed/cancelled here.
        shift(&mut self.group_test_pending);
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Confirm an inline rename from the group_rename_input.
    pub(crate) fn group_rename_confirm(&mut self, group_idx: usize, cx: &mut Context<Self>) {
        let new_name = self.group_rename_input.read(cx).value().trim().to_string();
        if sockrocket_core::config::group::valid_group_name(&new_name)
            && !self
                .groups
                .iter()
                .enumerate()
                .any(|(i, g)| i != group_idx && g.name == new_name)
            && let Some(g) = self.groups.get_mut(group_idx)
        {
            let previous = format!("group:{}", g.name);
            g.name = new_name.clone();
            for target in self
                .rules
                .iter_mut()
                .chain(self.router_rules.iter_mut().map(|(_, r)| r))
                .map(|r| &mut r.target)
                .chain(self.remote_rules.iter_mut().map(|list| &mut list.target))
                .chain(
                    self.device_rule_groups
                        .iter_mut()
                        .map(|link| &mut link.target),
                )
            {
                if *target == previous {
                    *target = format!("group:{new_name}");
                }
            }
            self.refresh_live_catalog(cx);
            self.schedule_persist(cx);
        }
        self.editing_group_index = None;
        cx.notify();
    }

    /// Add a node (by index) to a group; no-op if already a member.
    pub(crate) fn group_add_member(
        &mut self,
        group_idx: usize,
        node_idx: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.nodes.get(node_idx) else {
            return;
        };
        let fp = node_fingerprint(node);
        if let Some(g) = self.groups.get_mut(group_idx)
            && !g.members.contains(&fp)
            && g.members.len() < 256
        {
            g.members.push(fp);
            self.refresh_live_catalog(cx);
            self.schedule_persist(cx);
        }
        cx.notify();
    }

    /// Remove a member (by fingerprint) from a group; clears the group's
    /// current pick when it pointed at the removed member.
    pub(crate) fn group_remove_member(
        &mut self,
        group_idx: usize,
        member_fp: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(g) = self.groups.get_mut(group_idx) {
            g.members.retain(|m| m != member_fp);
            if g.current.as_deref() == Some(member_fp) {
                g.current = None;
            }
            self.refresh_live_catalog(cx);
            self.schedule_persist(cx);
        }
        cx.notify();
    }

    /// Kick a latency test of this group's members only; when the batch
    /// drains, finish_group_test() computes the pick (url-test = lowest
    /// latency, fallback = first reachable in order) and switches to it.
    pub(crate) fn group_test_now(&mut self, group_idx: usize, cx: &mut Context<Self>) {
        let Some(g) = self.groups.get(group_idx) else {
            return;
        };
        if !self.latency_testing.is_empty() {
            return;
        }
        let member_indices = resolve_members(g, &self.nodes);
        if member_indices.is_empty() {
            return;
        }
        // Never select a member using stale results while the new probes run.
        // The completion path is group-aware (group_test_pending), so the
        // generic min-latency auto-select must stay off for this batch.
        self.pending_latency_batch = member_indices.len();
        self.auto_select_best = false;
        self.auto_select_scope = Some(member_indices.clone());
        self.group_test_pending = Some(group_idx);
        for i in member_indices {
            self.test_node_latency_mode(i, true, cx);
        }
    }

    /// Batch drain for a group "Test Now": build probe results from the fresh
    /// latencies (failed probes left latency_ms = None), pick via the group's
    /// semantics, store the fingerprint as group.current and switch to it.
    fn finish_group_test(&mut self, group_idx: usize, cx: &mut Context<Self>) {
        let Some(g) = self.groups.get(group_idx) else {
            return;
        };
        let member_indices = resolve_members(g, &self.nodes);
        let probes: Vec<ProbeResult> = member_indices
            .iter()
            .map(|&i| (i, self.nodes[i].latency_ms))
            .collect();
        let pick = match g.gtype {
            GroupType::Fallback => fallback_pick(&self.nodes, &probes),
            _ => url_test_pick(&self.nodes, &probes),
        };
        let Some(fp) = pick else {
            return; // every member failed: keep the previous pick
        };
        let Some(idx) = self.nodes.iter().position(|n| node_fingerprint(n) == fp) else {
            return;
        };
        if let Some(g) = self.groups.get_mut(group_idx) {
            g.current = Some(fp);
        }
        let _ = idx;
        self.refresh_live_catalog(cx);
        self.schedule_persist(cx);
    }

    // === Proxy Control ===

    pub(crate) fn toggle_proxy(&mut self, cx: &mut Context<Self>) {
        if self.proxy_running {
            self.stop_proxy(cx);
        } else {
            self.start_proxy(cx);
        }
    }

    pub(crate) fn start_proxy(&mut self, cx: &mut Context<Self>) {
        if self.proxy_running {
            return;
        }

        if self.proxy_stopping {
            self.reconnect_pending = true;
            return;
        }
        let listeners = match Listeners::new(&self.listen_addr, self.socks_port, self.http_port) {
            Ok(value) => value,
            Err(err) => {
                self.proxy_status = format!("✗ {err}");
                cx.notify();
                return;
            }
        };
        let Some(index) = self.selected_node.filter(|&i| i < self.nodes.len()) else {
            self.proxy_status = format!("✗ {}", t("home.select_node"));
            cx.notify();
            return;
        };
        let selected_index = Some(index);
        let Some(final_outbound) = self.build_current_outbound() else {
            self.proxy_status = "✗ Cannot initialize this node. Check its configuration.".into();
            cx.notify();
            return;
        };

        // Swappable layer: the health monitor (auto-switch) and config
        // hot-reload replace the inner outbound without rebinding listeners.
        let swappable = std::sync::Arc::new(SwappableOutbound::new(final_outbound.clone()));
        let settings = self.dns.clone().unwrap_or_default();
        if let Err(error) = sockrocket_core::dns::configure_bootstrap(
            &settings,
            self.nodes.iter().map(|n| n.server.clone()),
        ) {
            self.proxy_status = format!("DNS configuration error: {error}");
            cx.notify();
            return;
        }
        match self.desktop_dns_config(&settings) {
            Ok(config) => swappable.publish(final_outbound, std::sync::Arc::new(config)),
            Err(error) => {
                self.proxy_status = format!("DNS configuration error: {error}");
                cx.notify();
                return;
            }
        }
        let service = ProxyService::with_outbound(SharedOutbound(swappable.clone()));
        let stats = service.stats().clone();

        // Health check setup: probes the active node and fails over to the
        // fastest reachable node when it dies. Entirely opt-in.
        let health_setup = (self.health_check.enabled && self.proxy_mode != ProxyMode::Direct)
            .then(|| {
                HealthCheckSetup::for_live_proxy(
                    self.health_check.clone(),
                    self.nodes.clone(),
                    selected_index,
                    swappable.clone(),
                )
            });
        let (health_tx, mut health_rx) = tokio::sync::mpsc::unbounded_channel();
        // Bridge for the monitor's event stream back into the UI task.
        let (health_events_tx, health_events_rx) =
            tokio::sync::oneshot::channel::<tokio::sync::watch::Receiver<Option<HealthEvent>>>();

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        self.proxy_session_id += 1;
        let session_id = self.proxy_session_id;
        self.proxy_stop_tx = Some(stop_tx);
        self.proxy_health_tx = Some(health_tx);
        self.proxy_verifying = true;
        self.proxy_stats = Some(stats);
        self.prev_bandwidth_snapshot = None;
        self.upload_speed_bps = 0.0;
        self.download_speed_bps = 0.0;
        self.proxy_running = true;
        self.connected_since = None;
        self.proxy_status = "Connecting...".to_string();
        self.proxy_validation_status = "Waiting for local proxy startup".to_string();
        // Track the actual endpoint even if a refresh arrives during startup.
        self.active_proxy_node = selected_index;
        self.proxy_swappable = Some(swappable);
        self.health_status = if health_setup.is_some() {
            "Monitoring node health...".to_string()
        } else {
            String::new()
        };
        // Persist auto_connect=true so a restart reconnects to this node.
        self.schedule_persist(cx);
        cx.notify();

        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            let join = handle.spawn(async move {
                let mut service = service;
                service.start(&listeners.bind.to_string(), listeners.socks_port, listeners.http_port).await?;
                if let Some(setup) = health_setup {
                    service.enable_health_check(setup);
                }
                if let Some(events) = service.health_events() {
                    let _ = health_events_tx.send(events);
                }
                let _ = ready_tx.send(());
                let mut lifecycle = service.subscribe_state();
                let failure = tokio::select! {
                    _ = stop_rx => None,
                    _ = async {
                        // Only the latest catalog is relevant after a burst of edits.
                        while let Some(mut setup) = health_rx.recv().await {
                            while let Ok(newer) = health_rx.try_recv() {
                                setup = newer;
                            }
                            match setup {
                                Some(setup) => service.restart_health_check(setup).await,
                                None => service.stop_health_check().await,
                            }
                        }
                    } => None,
                    error = async {
                        loop {
                            if let sockrocket_core::ProxyState::Error(message) = lifecycle.borrow().clone() {
                                break message;
                            }
                            if lifecycle.changed().await.is_err() { break "Proxy state channel closed".to_string(); }
                        }
                    } => Some(error),
                };
                service.stop().await;
                if let Some(message) = failure { anyhow::bail!(message); }
                Ok::<_, anyhow::Error>(())
            });

            if ready_rx.await.is_ok() {
                weak.update(cx, |this, cx| {
                    if this.proxy_session_id == session_id && this.proxy_running {
                        this.live_listeners = Some(listeners);
                        this.retry_validation(cx);
                    }
                }).ok();
            }
            let result = join.await;
            weak.update(cx, |this, cx| {
                if this.proxy_session_id != session_id { return; }
                this.proxy_stopping = false;
                this.proxy_stop_tx = None;
                if this.proxy_running {
                    this.release_listeners(cx);
                }
                this.proxy_status = match result {
                    Ok(Ok(())) => "Disconnected".into(),
                    Ok(Err(e)) => format!("✗ {e:#}"),
                    Err(e) => format!("✗ Task error: {e}"),
                };
                if std::mem::take(&mut this.reconnect_pending) {
                    this.start_proxy(cx);
                    if !this.proxy_running { this.tun_requested = false; }
                }
                this.schedule_persist(cx);
                cx.notify();
            }).ok();
        }).detach();

        // Health event consumer: forwards monitor events into UI state until
        // the service task drops the event sender (on stop).
        cx.spawn(async move |weak, cx| {
            let Ok(mut events) = health_events_rx.await else {
                return; // health check disabled or service failed to start
            };
            while events.changed().await.is_ok() {
                let Some(event) = events.borrow().clone() else {
                    continue;
                };
                let alive = weak
                    .update(cx, |this: &mut AppState, cx| {
                        if this.proxy_session_id != session_id || !this.proxy_running {
                            return;
                        }
                        this.on_health_event(event, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Apply a health monitor event to UI state.
    pub(crate) fn on_health_event(&mut self, event: HealthEvent, cx: &mut Context<Self>) {
        if !self.health_check.enabled || self.proxy_mode == ProxyMode::Direct {
            return;
        }
        match event {
            HealthEvent::ProbeOk { latency_ms } => {
                self.health_status = format!("✓ Node healthy ({} ms)", latency_ms);
            }
            HealthEvent::ProbeFailed {
                consecutive_failures,
                error,
            } => {
                self.health_status = format!(
                    "⚠ Health probe failed ×{} — {}",
                    consecutive_failures, error
                );
            }
            HealthEvent::AutoSwitched {
                node_index,
                node_name,
                node_key,
                previous_node_key,
                latency_ms,
            } => {
                if !self.health_check.enabled
                    || !self.health_check.auto_switch
                    || self
                        .proxy_swappable
                        .as_ref()
                        .and_then(|live| live.failover_index())
                        != Some(node_index)
                {
                    return;
                }
                if let Some(previous) = previous_node_key
                    && self.active_proxy_node != Some(node_index)
                    && self
                        .active_proxy_node
                        .and_then(|i| self.nodes.get(i))
                        .is_none_or(|node| node_fingerprint(node) != previous)
                {
                    // A manual hot swap superseded the queued failover event.
                    return;
                }
                let Some(node_index) = self
                    .nodes
                    .iter()
                    .position(|node| node_fingerprint(node) == node_key)
                else {
                    self.stop_proxy(cx);
                    self.health_status =
                        "Failover node was removed. Select a node to reconnect.".into();
                    cx.notify();
                    return;
                };
                self.active_proxy_node = Some(node_index);
                self.selected_node = Some(node_index);
                if let Some(node) = self.nodes.get_mut(node_index) {
                    node.latency_ms = Some(latency_ms);
                    self.nodes_generation = self.nodes_generation.wrapping_add(1);
                }
                self.proxy_status = format!("Connected — {} (auto-switched)", node_name);
                self.health_status =
                    format!("✓ Auto-switched to {} ({} ms)", node_name, latency_ms);
                if self.tun_enabled {
                    self.sync_tun_with_live(cx);
                }
                self.retry_validation(cx);
                // Persist the new active node so a restart keeps the healthy one.
                self.schedule_persist(cx);
            }
            HealthEvent::SwitchFailed { reason } => {
                self.health_status = format!("✗ Auto-switch failed: {}", reason);
            }
        }
        cx.notify();
    }

    // === Import ===

    fn subscription_proxy_addr(&self) -> Option<std::net::SocketAddr> {
        self.live_listeners.map(Listeners::socks)
    }

    pub(crate) fn import_subscription(&mut self, cx: &mut Context<Self>) {
        let url = self.import_url_input.read(cx).value().trim().to_string();
        if !self.persist_on_exit {
            return;
        }
        if sockrocket_core::config::subscription::validate_subscription_url(&url).is_err() {
            self.import_status = t("config.invalid_url").into();
            cx.notify();
            return;
        }
        // A repeat import is a refresh, including removal of retired nodes and
        // migration of references. Keep the URL even if the provider is offline.
        let index = match self.subscriptions.iter().position(|s| s.url == url) {
            Some(index) => index,
            None => {
                let index = self.subscriptions.len();
                self.subscriptions.push(Subscription {
                    name: format!("Sub {}", index + 1),
                    url,
                    format: "auto".into(),
                    last_updated: None,
                    refresh_interval_hours: 24,
                    refresh_revision: sockrocket_core::config::storage::new_subscription_revision(),
                });
                self.schedule_persist(cx);
                index
            }
        };
        self.import_status = t("config.importing").into();
        self.refresh_subscription(index, cx);
        cx.notify();
    }

    pub(crate) fn clear_nodes(&mut self, cx: &mut Context<Self>) {
        if self.proxy_running {
            self.stop_proxy(cx);
        }
        for sub in &mut self.subscriptions {
            sub.refresh_revision = sockrocket_core::config::storage::new_subscription_revision();
        }
        self.nodes.clear();
        self.selected_node = None;
        self.active_proxy_node = None;
        self.clear_node_indices();
        self.import_status = "Nodes cleared".to_string();
        self.proxy_validation_status = "Not validated".to_string();
        self.schedule_persist(cx);
        cx.notify();
    }

    // === Export / Dedup / LAN Share ===

    /// Nodes currently in scope for export & sharing: the batch selection if
    /// any, otherwise the full list.
    pub(crate) fn export_scope_nodes(&self) -> Vec<Node> {
        if self.selected_node_indices.is_empty() {
            self.nodes.clone()
        } else {
            let mut indices: Vec<usize> = self
                .selected_node_indices
                .iter()
                .copied()
                .filter(|&i| i < self.nodes.len())
                .collect();
            indices.sort_unstable();
            indices.into_iter().map(|i| self.nodes[i].clone()).collect()
        }
    }

    pub(crate) fn export_scope_label(&self) -> String {
        if self.selected_node_indices.is_empty() {
            format!("{} {}", t("nodes.all"), self.nodes.len())
        } else {
            format!(
                "{} {}",
                t("nodes.selected"),
                self.selected_node_indices.len()
            )
        }
    }

    pub(crate) fn copy_export_to_clipboard(&mut self, cx: &mut Context<Self>) {
        // No checkbox selection means "export all" (see export_scope_nodes).
        let nodes = self.export_scope_nodes();
        if nodes.is_empty() {
            self.export_status = "⚠ No nodes to export".to_string();
            cx.notify();
            return;
        }
        let text = self.export_format.render(&nodes);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.export_saved_path = None;
        self.export_status = format!(
            "✓ Copied {} node(s) as {} subscription",
            nodes.len(),
            self.export_format.as_str()
        );
        cx.notify();
    }

    /// Use the platform save dialog and the same private, atomic writer as configuration.
    pub(crate) fn save_export_to_file(&mut self, cx: &mut Context<Self>) {
        let nodes = self.export_scope_nodes();
        if nodes.is_empty() {
            self.export_status = "⚠ No nodes to export".into();
            cx.notify();
            return;
        }
        let format = self.export_format;
        let suggestion = format!("sockrocket-subscription.{}", format.file_extension());
        let directory = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .or_else(|| gui_state_path().and_then(|p| p.parent().map(PathBuf::from)))
            .unwrap_or_else(std::env::temp_dir);
        let dialog = cx.prompt_for_new_path(&directory, Some(&suggestion));
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            let result = match dialog.await {
                Ok(Ok(Some(path))) => {
                    let count = nodes.len();
                    let task = handle.spawn_blocking(move || {
                        let text = format.render(&nodes);
                        sockrocket_core::config::storage::atomic_write_private(
                            &path, &text, false,
                        )?;
                        Ok::<_, anyhow::Error>(path)
                    });
                    match task.await {
                        Ok(Ok(path)) => Ok((path, count)),
                        _ => Err("✗ Could not save the subscription. Check write permissions."),
                    }
                }
                Ok(Ok(None)) => return,
                _ => Err(t("config.error.picker")),
            };
            weak.update(cx, |this, cx| {
                match result {
                    Ok((path, count)) => {
                        this.export_status =
                            format!("✓ Saved {count} node(s) — {}", path.display());
                        this.export_saved_path = Some(path);
                    }
                    Err(message) => {
                        this.export_saved_path = None;
                        this.export_status = message.into();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn dedup_catalog(&mut self) -> usize {
        let key = |i: usize| self.nodes.get(i).map(node_fingerprint);
        let selected = self.selected_node.and_then(key);
        let active = self.active_proxy_node.and_then(key);
        let removed = dedup_nodes(&mut self.nodes);
        if removed > 0 {
            let locate = |fp: String| self.nodes.iter().position(|n| node_fingerprint(n) == fp);
            self.selected_node = selected.and_then(locate);
            self.active_proxy_node = active.and_then(locate);
            self.clear_node_indices();
        }
        removed
    }

    /// Remove nodes with identical credentials (protocol + address + port +
    /// password/UUID), keeping the first occurrence. Persisted immediately.
    pub(crate) fn dedup_nodes_action(&mut self, cx: &mut Context<Self>) {
        let _edit = self.begin_live_catalog_edit();
        let removed = self.dedup_catalog();
        if removed > 0 && self.active_proxy_node.is_some() {
            self.refresh_live_catalog(cx);
        }
        self.nodes_action_status = if removed > 0 {
            format!("✓ Removed {} duplicate(s)", removed)
        } else {
            "No duplicates found".to_string()
        };
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Push the current node scope + format into the share server's state.
    pub(crate) fn sync_share_state(&self) {
        if let Ok(mut state) = self.share_state.write() {
            state.nodes = self.shared_nodes();
            state.format = self.lan_share_format;
        }
    }

    pub(crate) fn toggle_lan_share(&mut self, cx: &mut Context<Self>) {
        if self.lan_share_starting {
            return;
        }
        if self.lan_share_on {
            if let Some(server) = self.share_server.take() {
                let handle = self.tokio_handle.clone();
                handle.spawn(async move {
                    server.stop().await;
                });
            }
            self.lan_share_on = false;
            self.lan_qr_visible = false;
            self.lan_share_scope.clear();
            self.sync_share_state();
            self.lan_share_status = "Stopped".to_string();
            cx.notify();
            return;
        }

        let Ok(port) = self
            .lan_share_port_input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
        else {
            self.lan_share_status = "✗ Invalid sharing port".into();
            cx.notify();
            return;
        };
        self.lan_share_scope = self
            .export_scope_nodes()
            .iter()
            .map(|n| (node_fingerprint(n), n.name.clone()))
            .collect();
        if self.lan_share_scope.is_empty() {
            self.lan_share_status = "⚠ No nodes to share".into();
            cx.notify();
            return;
        }
        self.lan_share_starting = true;
        self.lan_share_token = generate_token();
        self.share_state = new_shared_state(self.shared_nodes(), self.lan_share_format);
        let token = self.lan_share_token.clone();
        let state = self.share_state.clone();
        let handle = self.tokio_handle.clone();
        self.lan_share_status = "⏳ Starting...".to_string();
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = handle
                .spawn(async move { start_share_server("0.0.0.0", port, token, state).await })
                .await;
            weak.update(cx, |this: &mut AppState, cx| {
                this.lan_share_starting = false;
                if !matches!(result, Ok(Ok(_))) {
                    this.lan_share_scope.clear();
                    this.sync_share_state();
                }
                match result {
                    Ok(Ok(server)) => {
                        let bound = server.port();
                        this.lan_ip = local_lan_ip();
                        this.share_server = Some(server);
                        this.lan_share_on = true;
                        this.lan_share_status = if this.lan_ip.is_some() {
                            format!("✓ Sharing on LAN port {}", bound)
                        } else {
                            format!(
                                "✓ Sharing on port {} (no LAN IP detected, URL uses 127.0.0.1)",
                                bound
                            )
                        };
                    }
                    Ok(Err(err)) => {
                        this.lan_share_status = format!("✗ Failed to start: {:#}", err);
                    }
                    Err(err) => {
                        this.lan_share_status = format!("✗ Failed to start: {}", err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn set_lan_share_format(
        &mut self,
        format: SubscriptionFormat,
        cx: &mut Context<Self>,
    ) {
        self.lan_share_format = format;
        if let Ok(mut state) = self.share_state.write() {
            state.format = format;
        }
        cx.notify();
    }

    /// Full subscription URL for LAN clients (shown + QR-encoded when on).
    pub(crate) fn lan_share_url(&self) -> Option<String> {
        if !self.lan_share_on {
            return None;
        }
        let server = self.share_server.as_ref()?;
        let host = self
            .lan_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        Some(format!(
            "http://{}:{}/sub?token={}&format={}",
            host,
            server.port(),
            self.lan_share_token,
            self.lan_share_format.as_str()
        ))
    }

    // === Latency Test ===

    pub(crate) fn test_node_latency(&mut self, index: usize, cx: &mut Context<Self>) {
        self.test_node_latency_mode(index, false, cx);
    }

    fn test_node_latency_mode(&mut self, index: usize, real: bool, cx: &mut Context<Self>) {
        if self.latency_testing.contains(&index)
            || (self.group_test_pending.is_some()
                && self
                    .auto_select_scope
                    .as_ref()
                    .is_some_and(|s| !s.contains(&index)))
        {
            return;
        }
        let node = match self.nodes.get(index) {
            Some(n) => n.clone(),
            None => return,
        };

        let generation = self.probe_generation;
        let probe_identity = node_fingerprint(&node);

        // Mark as testing; keep the previous latency value visible while the test
        // runs (cleared only if the new test fails).  Clear the failed flag so the
        // spinner renders instead of "✗" while in-flight.
        self.latency_testing.insert(index);
        self.latency_failed.remove(&index);
        self.latency_fail_reason.remove(&index);
        cx.notify();

        let handle = self.tokio_handle.clone();
        let semaphore = self.latency_semaphore.clone();

        cx.spawn(async move |weak, cx| {
            let result = handle
                .spawn(async move {
                    // Acquire semaphore to cap concurrent tests (avoids saturating
                    // the local network when testing many nodes simultaneously).
                    let _permit = semaphore.acquire_owned().await.ok();

                    if !real && !matches!(&node.protocol,
                        sockrocket_core::ProxyProtocol::Tuic { .. }
                        | sockrocket_core::ProxyProtocol::Hysteria2 { .. }
                        | sockrocket_core::ProxyProtocol::Wireguard { .. }) {
                        return sockrocket_core::node_tcp_latency_test(&node, 3)
                            .await.map_err(|e| (format!("{e:#}"), sockrocket_core::classify_probe_error(&e)));
                    }
                    // Unwarmed: this outbound lives only for the latency
                    // probe; a warming pool would fire a full round of
                    // pre-connect handshakes per tested node.
                    let outbound = sockrocket_core::create_outbound_unwarmed(&node)
                        // Outbound construction failures are local config
                        // problems, not network reachability.
                        .map_err(|e| (format!("{:#}", e), sockrocket_core::ProbeFailureKind::Other))?;
                    // Publish successful proxy probes immediately. TCP is only
                    // useful as a diagnostic after the authoritative probe fails.
                    let http_result = sockrocket_core::quick_http_latency_test(&outbound, 5).await;
                    match http_result {
                        Ok(ms) => Ok(ms),
                        Err(http_err) => {
                            // Classify the authoritative proxy-probe failure so
                            // the UI can show why the node is unreachable.
                            let kind = sockrocket_core::classify_probe_error(&http_err);
                            let tcp_result = sockrocket_core::node_tcp_latency_test(&node, 2).await;
                            let msg = match tcp_result {
                                Ok(_) => format!(
                                    "proxy probe failed: {:#} (tcp port reachable but node unusable)",
                                    http_err
                                ),
                                Err(tcp_err) => format!(
                                    "proxy probe failed: {:#}; tcp fallback failed: {:#}",
                                    http_err, tcp_err
                                ),
                            };
                            Err((msg, kind))
                        }
                    }
                })
                .await;

            weak.update(cx, |this: &mut AppState, cx| {
                if this.probe_generation != generation { return; }
                let index = if this.nodes.get(index)
                    .is_some_and(|n| node_fingerprint(n) == probe_identity) {
                    index
                } else if let Some(current) = this.nodes.iter()
                    .position(|n| node_fingerprint(n) == probe_identity) {
                    current
                } else {
                    this.pending_latency_batch = this.pending_latency_batch.saturating_sub(1);
                    if this.pending_latency_batch == 0 {
                        this.auto_select_best = false;
                        this.auto_select_scope = None;
                        this.group_test_pending = None;
                    }
                    cx.notify();
                    return; // Deleted/replaced nodes must not receive old probe results.
                };

                this.latency_testing.remove(&index);
                match result {
                    Ok(Ok(ms)) => {
                        this.latency_failed.remove(&index);
                        this.latency_fail_reason.remove(&index);
                        if let Some(n) = this.nodes.get_mut(index) {
                            n.latency_ms = Some(ms);
                        }
                    }
                    Ok(Err((_, kind))) => {
                        this.latency_failed.insert(index);
                        this.latency_fail_reason.insert(index, kind);
                        if let Some(n) = this.nodes.get_mut(index) {
                            n.latency_ms = None;
                        }
                    }
                    Err(_) => {
                        this.latency_failed.insert(index);
                        this.latency_fail_reason
                            .insert(index, sockrocket_core::ProbeFailureKind::Other);
                        if let Some(n) = this.nodes.get_mut(index) {
                            n.latency_ms = None;
                        }
                    }
                }
                // A latency value changed → re-sort the Nodes page once.
                this.nodes_generation = this.nodes_generation.wrapping_add(1);
                // Batch test tracking: decrement counter and auto-select best when done
                if this.pending_latency_batch > 0 {
                    this.pending_latency_batch -= 1;
                    if this.pending_latency_batch == 0 {
                        if let Some(gi) = this.group_test_pending.take() {
                            // Group "Test Now" batch: pick via the group's own
                            // semantics (url-test / fallback) and switch.
                            this.finish_group_test(gi, cx);
                        } else if this.auto_select_best {
                            // Find the fastest node, restricted to the batch
                            // scope when set.
                            let scope = this.auto_select_scope.take();
                            let best = this
                                .nodes
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| {
                                    scope.as_ref().is_none_or(|s| s.contains(i))
                                })
                                .filter_map(|(i, n)| n.latency_ms.map(|ms| (i, ms)))
                                .min_by_key(|&(_, ms)| ms)
                                .map(|(i, _)| i);
                            if let Some(best_idx) = best {
                                this.activate_node(best_idx, cx);
                                // Keep group "current" pointers consistent
                                // with the auto-selected pick.
                                let fp = node_fingerprint(&this.nodes[best_idx]);
                                for g in &mut this.groups {
                                    if g.members.contains(&fp) {
                                        g.current = Some(fp.clone());
                                    }
                                }
                            }
                        }
                        // Always reset the flags when a batch drains — leaving
                        // auto_select_best set would leak into the next batch.
                        this.auto_select_best = false;
                        this.auto_select_scope = None;
                    }
                }
                this.schedule_metadata_persist(cx); // coalesces latency-only updates
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn test_all_latency(&mut self, cx: &mut Context<Self>) {
        if self.pending_latency_batch > 0 {
            return;
        }
        let count = self.nodes.len();
        self.pending_latency_batch = count; // include probes already running
        self.auto_select_best = false;
        self.auto_select_scope = None;
        self.group_test_pending = None;
        for i in 0..count {
            self.test_node_latency(i, cx);
        }
    }

    pub(crate) fn test_all_real_latency(&mut self, cx: &mut Context<Self>) {
        if self.pending_latency_batch > 0 {
            return;
        }
        self.pending_latency_batch = self.nodes.len();
        self.auto_select_best = false;
        self.auto_select_scope = None;
        self.group_test_pending = None;
        for i in 0..self.nodes.len() {
            self.test_node_latency_mode(i, true, cx);
        }
    }

    /// Test all nodes and automatically switch to the fastest one when done.
    pub(crate) fn test_all_and_select_best(&mut self, cx: &mut Context<Self>) {
        if !self.latency_testing.is_empty() {
            return;
        }
        let count = self.nodes.len();
        if count == 0 {
            return;
        }
        self.pending_latency_batch = count;
        self.auto_select_best = true;
        self.auto_select_scope = None;
        self.group_test_pending = None;
        for i in 0..count {
            self.test_node_latency_mode(i, true, cx);
        }
    }

    // === Settings ===

    /// Query GitHub Releases and surface an update affordance in Settings → About.
    pub(crate) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        self.settings_status = "Checking for updates…".to_string();
        self.update_download_url = None;
        cx.notify();

        let handle = self.tokio_handle.clone();
        let current = env!("CARGO_PKG_VERSION").to_string();
        let prefer = sockrocket_core::preferred_gui_asset().map(|s| s.to_string());

        cx.spawn(async move |weak, cx| {
            let result = handle
                .spawn(async move {
                    sockrocket_core::check_for_update(&current, prefer.as_deref()).await
                })
                .await;
            weak.update(cx, |this, cx| {
                match result {
                    Ok(Ok(check)) => {
                        use sockrocket_core::UpdateAvailability;
                        match check.availability {
                            UpdateAvailability::UpToDate => {
                                this.update_download_url = None;
                                this.settings_status = format!(
                                    "✓ Up to date (v{})",
                                    check.current
                                );
                            }
                            UpdateAvailability::Available => {
                                let url = check
                                    .asset_url
                                    .clone()
                                    .unwrap_or_else(|| check.html_url.clone());
                                this.update_download_url = Some(url);
                                let asset = check
                                    .asset_name
                                    .as_deref()
                                    .unwrap_or("release page");
                                this.settings_status = format!(
                                    "✓ Update available: v{} → v{} ({}). Settings are kept — only the app is replaced.",
                                    check.current, check.latest, asset
                                );
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        this.update_download_url = None;
                        this.settings_status = format!("✗ Update check failed: {e}");
                    }
                    Err(e) => {
                        this.update_download_url = None;
                        this.settings_status = format!("✗ Update check task failed: {e}");
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Flush `gui-state.yaml` (nodes, subs, rules, settings), then open the
    /// installer download. Never overwrites user data — config lives outside
    /// the app bundle (Application Support / APPDATA / XDG_CONFIG_HOME).
    pub(crate) fn open_update_download(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self.update_download_url.clone() else {
            self.settings_status =
                "⚠ No update download ready — check for updates first".to_string();
            cx.notify();
            return;
        };
        // Persist latest in-memory state before the user quits to install.
        self.schedule_persist(cx);
        self.settings_status = format!(
            "✓ Opening download. {}",
            sockrocket_gui::i18n::t("settings.about.update_keep_config")
        );
        cx.notify();
        cx.open_url(&url);
    }

    pub(crate) fn apply_settings(&mut self, cx: &mut Context<Self>) {
        let addr = self.listen_addr_input.read(cx).value().trim().to_string();
        let socks = self.socks_port_input.read(cx).value().trim().to_string();
        let http = self.http_port_input.read(cx).value().trim().to_string();

        if addr.is_empty() {
            self.settings_status = "✗ Listen address cannot be empty".to_string();
            cx.notify();
            return;
        }

        let socks_port = match socks.parse::<u16>() {
            Ok(port) => port,
            Err(_) => {
                self.settings_status = format!("✗ Invalid SOCKS5 port: {}", socks);
                cx.notify();
                return;
            }
        };
        let http_port = match http.parse::<u16>() {
            Ok(port) => port,
            Err(_) => {
                self.settings_status = format!("✗ Invalid HTTP port: {}", http);
                cx.notify();
                return;
            }
        };

        let addr = match Listeners::new(&addr, socks_port, http_port) {
            Ok(listeners) => listeners.bind.to_string(),
            Err(error) => {
                self.settings_status = format!("✗ {error}");
                cx.notify();
                return;
            }
        };
        let changed = self.listen_addr != addr
            || self.socks_port != socks_port
            || self.http_port != http_port;

        self.listen_addr = addr;
        self.socks_port = socks_port;
        self.http_port = http_port;
        self.schedule_persist(cx);

        self.settings_status = if changed {
            if self.proxy_running {
                "✓ Settings applied. Restarting proxy with new ports.".to_string()
            } else {
                "✓ Settings applied".to_string()
            }
        } else {
            "✓ Settings already up to date".to_string()
        };

        if changed && self.proxy_running {
            self.restart_proxy_with_current_state(cx);
        }
        cx.notify();
    }

    pub(crate) fn start_tun(&mut self, cx: &mut Context<Self>) {
        // Guard against re-entry: block if already running OR if the startup
        // task is still in-flight (tun_enabled is false during the ~30 s setup).
        if self.tun_enabled || self.tun_starting {
            return;
        }
        if !self.proxy_running {
            self.tun_status = "⚠ Start proxy first".to_string();
            cx.notify();
            return;
        }

        // TUN needs Administrator (Windows) or root (macOS). When launched
        // unprivileged, relaunch through the OS auth prompt carrying
        // `--tun-admin-pending`; the elevated instance auto-starts TUN on
        // arrival.
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if !sockrocket_core::tun_privileged() {
            tracing::info!("[tun-elev] not privileged — relaunching elevated off the GPUI thread");
            if !self.persist_on_exit {
                self.tun_status = "Cannot restart without a readable configuration.".into();
                cx.notify();
                return;
            }
            self.elevation_pending = true;
            self.tun_status = "Waiting for administrator approval…".to_string();
            cx.notify();

            // Elevation dialogs (UAC / macOS auth) must NOT run on the GPUI
            // main thread while we hold a mutable borrow of `App` inside this
            // click callback — re-entrant paint/activation can panic. Run on a
            // plain OS thread so the main loop is free before the dialog appears.
            let mut snapshot = self.snapshot_config();
            snapshot.active_node = self.active_proxy_node;
            let generation = crate::persistence::enqueue(snapshot, self.config_watch.clone());
            let handle = self.tokio_handle.clone();
            cx.spawn(async move |weak, cx| {
                let result = handle
                    .spawn_blocking(move || {
                        crate::persistence::wait(generation)?;
                        let path = gui_state_path()
                            .ok_or_else(|| anyhow::anyhow!("Missing config directory"))?;
                        crate::config_access::with_handoff(&path, || {
                            sockrocket_core::relaunch_elevated(&["--tun-admin-pending"])
                        })
                    })
                    .await;
                weak.update(cx, |this, cx| {
                    this.elevation_pending = false;
                    match result {
                        Ok(Ok(())) => cx.quit(),
                        Ok(Err(error)) => this.tun_status = format!("Elevation failed: {error}"),
                        Err(_) => this.tun_status = "Administrator approval failed".into(),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }

        // Use the live exit even if a failover event is still queued in the UI.
        let Some(live) = &self.proxy_swappable else {
            return;
        };
        let final_outbound = live.current();
        let session_id = self.proxy_session_id;
        let node = live
            .failover_index()
            .or(self.active_proxy_node)
            .and_then(|i| self.nodes.get(i).cloned());
        let proxy_server_host = node.as_ref().map(|node| node.server.clone());

        let group_proxy_hosts: Vec<String> = self
            .groups
            .iter()
            .flat_map(|g| resolve_members(g, &self.nodes))
            .map(|i| self.nodes[i].server.clone())
            .collect();

        // Wrap in a swappable layer so a later node change can redirect TUN's
        // outbound with `set()` — keeping TUN (and the default route) up —
        // instead of tearing the device down and rebuilding it.
        let tun_swappable = std::sync::Arc::new(SwappableOutbound::new(final_outbound.clone()));
        let settings = self.dns.clone().unwrap_or_default();
        if sockrocket_core::dns::configure_bootstrap(
            &settings,
            self.nodes.iter().map(|n| n.server.clone()),
        )
        .is_err()
        {
            self.tun_status = "Invalid DNS settings".into();
            cx.notify();
            return;
        }
        match self.desktop_dns_config(&settings) {
            Ok(config) => tun_swappable.publish(final_outbound, std::sync::Arc::new(config)),
            Err(error) => {
                self.tun_status = format!("DNS configuration error: {error}");
                cx.notify();
                return;
            }
        }
        self.tun_swappable = Some(tun_swappable.clone());
        let tun_outbound = SharedOutbound(tun_swappable.clone() as std::sync::Arc<dyn Outbound>);
        let tun_stats = self.proxy_stats.clone().unwrap_or_default();
        let manual_mtu = self.tun_mtu;
        let mtu_cache = gui_state_path().map(|path| path.with_file_name("tun-mtu.json"));

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(());
        self.tun_stop_tx = Some(stop_tx);
        self.tun_starting = true;
        self.tun_status = "Preparing TUN driver…".into();
        cx.notify();

        let handle = self.tokio_handle.clone();
        let cancellation = stop_rx.clone();
        cx.spawn(async move |weak, cx| {
            // A blocking OS operation cannot be aborted safely. Keep ownership
            // until it drains, and check for cancellation before each side effect.
            let result = handle
                .spawn(async move {
                    #[cfg(target_os = "windows")]
                    sockrocket_core::ensure_wintun_dll().await?;
                    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(30);
                        let check = || -> anyhow::Result<()> {
                            anyhow::ensure!(
                                matches!(cancellation.has_changed(), Ok(false)),
                                "TUN cancelled"
                            );
                            anyhow::ensure!(
                                std::time::Instant::now() < deadline,
                                "TUN preparation timed out"
                            );
                            Ok(())
                        };
                        check()?;
                        ensure_network_guardian()?;
                        let mut ips = proxy_server_host
                            .as_deref()
                            .map(resolve_to_ips)
                            .unwrap_or_default();
                        anyhow::ensure!(!ips.is_empty(), "TUN could not resolve the active node");
                        let targets = if manual_mtu.is_none() {
                            ips.as_slice()
                        } else {
                            &[]
                        };
                        let mtu = sockrocket_core::proxy::tun::mtu::select(
                            node.as_ref(),
                            targets,
                            manual_mtu,
                            mtu_cache.as_deref(),
                        )?;
                        for host in group_proxy_hosts
                            .into_iter()
                            .collect::<std::collections::HashSet<_>>()
                        {
                            check()?;
                            ips.extend(resolve_to_ips(&host));
                        }
                        check()?;
                        let tun = TunProxy::start_with_mtu_and_stats(
                            tun_outbound,
                            None,
                            None,
                            tun_stats,
                            mtu,
                        )?;
                        check()?;
                        let guard = setup_tun_routes(&tun.route_info(), &ips)?;
                        Ok((tun, guard))
                    })
                    .await?
                })
                .await;

            let failure = match result {
                Ok(Ok((mut tun, guard))) => {
                    let mut unexpected = tun.take_unexpected_exit();
                    let accepted = weak
                        .update(cx, |this, cx| {
                            if !this.proxy_running
                                || this.proxy_session_id != session_id
                                || this.tun_stop_tx.is_none()
                            {
                                return false;
                            }
                            this.tun_starting = false;
                            this.tun_enabled = true;
                            if !this.sync_tun_with_live(cx) {
                                return false;
                            }
                            this.tun_status = "✅ TUN active".into();
                            this.schedule_persist(cx);
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    let failed = accepted
                        && tokio::select! {
                            biased;
                            _ = stop_rx.changed() => false,
                            _ = async {
                                if let Some(rx) = unexpected.take() {
                                    let _ = rx.await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => true,
                        };
                    // Restore first. Closing the adapter first can lose the
                    // original gateway on macOS.
                    let _ = handle.spawn_blocking(move || guard.restore()).await;
                    tun.stop().await;
                    failed.then(|| t("connection.tun_exit").to_string())
                }
                Ok(Err(error)) => Some(format!("✗ {error:#}")),
                Err(_) => Some(t("connection.tun_exit").to_string()),
            };
            weak.update(cx, |this, cx| {
                let cancelled = this.tun_stop_tx.take().is_none();
                this.tun_starting = false;
                this.tun_enabled = false;
                this.tun_swappable = None;
                this.tun_status = failure
                    .filter(|_| !cancelled)
                    .unwrap_or_else(|| "Disabled".into());
                // A new request received while the old session was stopping
                // belongs to the new session, even if the old setup failed.
                this.start_requested_tun(cx);
                this.schedule_persist(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn stop_tun(&mut self, cx: &mut Context<Self>) {
        self.tun_requested = false;
        if let Some(tx) = self.tun_stop_tx.take() {
            let _ = tx.send(());
            self.tun_status = "Stopping TUN...".into();
        } else if !self.elevation_pending {
            self.tun_status = "Disabled".into();
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    // === Node Management ===

    pub(crate) fn clear_node_indices(&mut self) {
        self.editing_node_index = None;
        self.qr_expanded_node = None;
        self.probe_generation = self.probe_generation.wrapping_add(1);
        self.latency_testing.clear();
        self.latency_failed.clear();
        self.latency_fail_reason.clear();
        self.selected_node_indices.clear();
        self.pending_latency_batch = 0;
        self.auto_select_best = false;
        self.auto_select_scope = None;
        self.group_test_pending = None;
    }

    /// Pin the live selection before changing any indices. A monitor commit
    /// can precede its UI event, so the displayed node alone is insufficient.
    pub(crate) fn begin_live_catalog_edit(&mut self) -> Option<impl Drop + use<>> {
        let (active, edit) = self
            .proxy_swappable
            .as_ref()?
            .begin_catalog_edit(self.active_proxy_node);
        if active != self.active_proxy_node {
            if self.selected_node == self.active_proxy_node {
                self.selected_node = active;
            }
            self.active_proxy_node = active;
            if let Some(node) = active.and_then(|i| self.nodes.get(i)) {
                self.proxy_status = format!("Connected — {} (auto-switched)", node.name);
            }
        }
        Some(edit)
    }

    /// A catalog edit can change the candidates without changing the
    /// connected endpoint. Preserve the separate highlighted row.
    pub(crate) fn refresh_live_catalog(&mut self, cx: &mut Context<Self>) {
        if !self.proxy_running {
            return;
        }
        let highlighted = self.selected_node;
        self.selected_node = self.active_proxy_node;
        let swapped = self.active_proxy_node.is_some() && self.apply_outbound_hot_swap(cx);
        self.selected_node = highlighted;
        if !swapped {
            if highlighted.is_some() && highlighted == self.active_proxy_node {
                self.restart_proxy_with_current_state(cx);
            } else {
                // Never activate an unrelated row or keep probing removed nodes.
                self.stop_proxy(cx);
                self.proxy_status = "Nodes changed. Select a node to reconnect.".into();
            }
        }
    }

    pub(crate) fn delete_node(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.nodes.len() {
            return;
        }
        let _edit = self.begin_live_catalog_edit();
        // Stop proxy if deleting the active node
        if self.proxy_running && self.active_proxy_node == Some(index) {
            self.stop_proxy(cx);
        }
        self.nodes.remove(index);
        self.editing_node_index = None;
        self.qr_expanded_node = None;
        self.auto_select_best = false;
        self.group_test_pending = None;
        // Adjust selected/active indices
        if let Some(sel) = self.selected_node {
            if sel == index {
                self.selected_node = None;
            } else if sel > index {
                self.selected_node = Some(sel - 1);
            }
        }
        if let Some(act) = self.active_proxy_node {
            if act == index {
                self.active_proxy_node = None;
            } else if act > index {
                self.active_proxy_node = Some(act - 1);
            }
        }
        // Remap index-keyed sets: drop the removed index, shift entries above
        // it down by one — otherwise latency spinners/fail marks and batch
        // checkboxes end up attached to the wrong rows.
        for set in [
            &mut self.latency_testing,
            &mut self.latency_failed,
            &mut self.selected_node_indices,
        ] {
            set.remove(&index);
            let remapped = set
                .iter()
                .map(|&i| if i > index { i - 1 } else { i })
                .collect();
            *set = remapped;
        }
        // Same remap for the failure-reason map (keyed by node index too).
        self.latency_fail_reason.remove(&index);
        self.latency_fail_reason = std::mem::take(&mut self.latency_fail_reason)
            .into_iter()
            .map(|(i, k)| (if i > index { i - 1 } else { i }, k))
            .collect();
        if self.active_proxy_node.is_some() {
            self.refresh_live_catalog(cx);
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn delete_all_nodes(&mut self, cx: &mut Context<Self>) {
        self.clear_nodes(cx);
    }

    pub(crate) fn sort_nodes_by_latency(&mut self, cx: &mut Context<Self>) {
        let _edit = self.begin_live_catalog_edit();
        let remap = sockrocket_gui::node_list::sort_by_latency(&mut self.nodes);
        let map = |i: usize| remap.get(i).copied();
        self.selected_node = self.selected_node.and_then(map);
        self.editing_node_index = self.editing_node_index.and_then(map);
        self.qr_expanded_node = self.qr_expanded_node.and_then(map);
        self.active_proxy_node = self.active_proxy_node.and_then(map);
        self.selected_node_indices = self.selected_node_indices.drain().filter_map(map).collect();
        self.latency_failed = self.latency_failed.drain().filter_map(map).collect();
        self.latency_testing = self.latency_testing.drain().filter_map(map).collect();
        self.latency_fail_reason = self
            .latency_fail_reason
            .drain()
            .filter_map(|(i, kind)| map(i).map(|new| (new, kind)))
            .collect();
        if let Some(scope) = &mut self.auto_select_scope {
            *scope = scope.iter().copied().filter_map(map).collect();
        }
        if self.active_proxy_node.is_some() && remap.iter().enumerate().any(|(i, &j)| i != j) {
            self.refresh_live_catalog(cx);
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    // === Node Selection ===

    /// Build the outbound for the currently selected node + proxy mode.
    ///
    /// Mirrors the construction in `start_proxy` so node switches can produce
    /// the same outbound without going through a full restart.
    fn build_current_outbound(&self) -> Option<SharedOutbound> {
        if self.proxy_mode == ProxyMode::Direct {
            return Some(SharedOutbound::direct());
        }
        let node = self.selected_node.and_then(|i| self.nodes.get(i))?;
        let outbound = match create_outbound(node) {
            Ok(o) => o,
            Err(_) => {
                tracing::warn!("Cannot build outbound for configured node");
                return None;
            }
        };
        Some(match self.proxy_mode {
            ProxyMode::Global => outbound,
            ProxyMode::Rule => apply_proxy_mode(
                outbound,
                &ProxyMode::Rule,
                self.desktop_ruleset(),
                &self.groups,
                &self.nodes,
            ),
            ProxyMode::Direct => SharedOutbound::direct(),
        })
    }

    /// Keep old bypass routes until teardown so existing streams can drain.
    fn prepare_tun_bypass(&mut self, index: Option<usize>) -> bool {
        let mut ips = index
            .and_then(|i| self.nodes.get(i))
            .map(|node| resolve_to_ips(&node.server))
            .unwrap_or_default();
        if ips.is_empty() {
            self.tun_status = "Node switch needs a TUN restart: cannot resolve the node".into();
            return false;
        }
        for group in &self.groups {
            for i in resolve_members(group, &self.nodes) {
                ips.extend(resolve_to_ips(&self.nodes[i].server));
            }
        }
        if sockrocket_core::update_tun_bypass_ips(&ips).is_err() {
            self.tun_status = "Node switch needs a TUN restart: bypass routes not ready".into();
            return false;
        }
        true
    }

    /// Health failover replaces the local proxy first. Only switch TUN after
    /// preparing a route that keeps the replacement outside the tunnel.
    fn sync_tun_with_live(&mut self, cx: &mut Context<Self>) -> bool {
        if let (Some(proxy), Some(tun)) = (&self.proxy_swappable, self.tun_swappable.clone()) {
            let latest = proxy.current();
            if std::sync::Arc::ptr_eq(&latest.0, &tun.current().0) {
                return true;
            }
            let index = proxy.failover_index().or(self.active_proxy_node);
            if self.prepare_tun_bypass(index) {
                tun.set(latest);
                return true;
            }
        }
        self.stop_tun(cx);
        self.health_status = "TUN stopped. The new node's bypass route is unavailable.".into();
        false
    }

    /// Redirect the running proxy (and TUN, if on) to a new outbound in place.
    ///
    /// Both the local SOCKS/HTTP servers and the TUN proxy hold a swappable
    /// wrapper, so replacing the inner connector takes effect on the next
    /// connection **without** rebinding listeners or tearing down the TUN
    /// device. That is what makes TUN behave as a persistent mode: switching
    /// nodes no longer drops the default route.
    ///
    /// Returns `true` if the live outbound was updated in place.
    fn apply_outbound_hot_swap(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(final_outbound) = self.build_current_outbound() else {
            return false;
        };
        if self.tun_enabled && !self.prepare_tun_bypass(self.selected_node) {
            return false;
        }
        let settings = self.dns.clone().unwrap_or_default();
        let Ok(dns_config) = self.desktop_dns_config(&settings) else {
            return false;
        };
        if sockrocket_core::dns::configure_bootstrap(
            &settings,
            self.nodes.iter().map(|n| n.server.clone()),
        )
        .is_err()
        {
            return false;
        }
        let dns_config = std::sync::Arc::new(dns_config);
        let mut swapped = false;
        if let Some(swappable) = &self.proxy_swappable {
            swappable.publish(final_outbound.clone(), dns_config.clone());
            if !self.send_health_policy(self.selected_node) {
                return false;
            }
            swapped = true;
        }
        if self.tun_enabled
            && let Some(swappable) = &self.tun_swappable
        {
            swappable.publish(final_outbound.clone(), dns_config.clone());
            swapped = true;
        }
        if swapped {
            self.active_proxy_node = self.selected_node;
            self.retry_validation(cx);
            tracing::info!(
                "hot-swapped outbound to {:?} (tun_enabled={})",
                self.selected_node.map(|i| self.nodes[i].name.clone()),
                self.tun_enabled
            );
            cx.notify();
        }
        swapped
    }

    pub(crate) fn select_node(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected_node = Some(index);
        self.auto_select_best = false;
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn switch_to_node(&mut self, index: usize, cx: &mut Context<Self>) {
        self.activate_node(index, cx);
    }

    pub(crate) fn set_proxy_mode(&mut self, mode: ProxyMode, cx: &mut Context<Self>) {
        if self.proxy_mode == mode {
            return;
        }
        self.proxy_mode = mode;
        self.schedule_persist(cx);

        if self.proxy_running {
            self.refresh_live_catalog(cx);
        }
        cx.notify();
    }

    pub(crate) fn cycle_proxy_mode(&mut self, cx: &mut Context<Self>) {
        let next = match self.proxy_mode {
            ProxyMode::Global => ProxyMode::Rule,
            ProxyMode::Rule => ProxyMode::Direct,
            ProxyMode::Direct => ProxyMode::Global,
        };
        self.set_proxy_mode(next, cx);
    }

    pub(crate) fn activate_node(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.nodes.len() {
            return;
        }
        self.selected_node = Some(index);
        self.auto_select_best = false;

        // Already connected to this node — nothing to do.
        if self.proxy_running && self.active_proxy_node == Some(index) {
            cx.notify();
            return;
        }

        if self.proxy_running {
            // Same as switch_to_node: swap in place so TUN stays up.
            if !self.apply_outbound_hot_swap(cx) {
                self.active_proxy_node = Some(index);
                self.restart_proxy_with_current_state(cx);
            } else {
                self.schedule_persist(cx);
            }
            return;
        }

        self.start_proxy(cx);
    }

    pub(crate) fn persist_gui_state(&mut self) {
        // An unreadable startup config is not an empty configuration. Even
        // if permissions are repaired later, reload the saved data before
        // allowing the temporary UI state to replace it.
        if !self.persist_on_exit {
            self.persistence_error = Some("Saved configuration must be reloaded before changes can be saved. Existing data has been preserved.".to_string());
            return;
        }
        let config = self.storage_snapshot();

        // Keep the LAN share server (if running) serving the latest list.
        if let Ok(mut state) = self.share_state.write() {
            state.nodes = self.shared_nodes();
        }

        let generation = crate::persistence::enqueue(config, self.config_watch.clone());
        match crate::persistence::wait(generation) {
            Ok(()) => {
                self.persistence_error = None;
                self.persist_on_exit = true;
            }
            Err(err) => {
                tracing::error!("failed to persist GUI state: {}", err);
                let message = "Changes could not be saved. Keep the app open to avoid losing unsaved changes.";
                self.persistence_error = Some(message.to_string());
                self.settings_status = format!("✗ {message}");
                self.import_status = format!("✗ {message}");
            }
        }
    }

    pub(crate) fn reload_dns_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dns_draft = self.dns.clone().unwrap_or_default();
        self.dns_form_baseline = self.dns_draft.clone();
        self.dns_direct_input.update(cx, |input, cx| {
            input.set_value(self.dns_draft.direct_servers.join("\n"), window, cx)
        });
        self.dns_proxy_input.update(cx, |input, cx| {
            input.set_value(self.dns_draft.proxy_servers.join("\n"), window, cx)
        });
        self.dns_bootstrap_input.update(cx, |input, cx| {
            input.set_value(
                self.dns_draft
                    .bootstrap_servers
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
                window,
                cx,
            )
        });
        cx.notify();
    }

    pub(crate) fn apply_dns_settings(&mut self, cx: &mut Context<Self>) {
        if self.dns.clone().unwrap_or_default() != self.dns_form_baseline {
            self.settings_status =
                "⚠ DNS changed outside this form. Reload saved DNS before applying.".into();
            cx.notify();
            return;
        }
        let mut settings = self.dns_draft.clone();
        let lines = |text: String| {
            text.lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        settings.direct_servers = lines(self.dns_direct_input.read(cx).value().to_string());
        settings.proxy_servers = lines(self.dns_proxy_input.read(cx).value().to_string());
        settings.bootstrap_servers =
            match lines(self.dns_bootstrap_input.read(cx).value().to_string())
                .iter()
                .map(|s| s.parse())
                .collect::<std::result::Result<Vec<_>, _>>()
            {
                Ok(servers) => servers,
                Err(_) => {
                    self.settings_status =
                        "✗ Bootstrap DNS requires IP:port entries (bracket IPv6 addresses).".into();
                    cx.notify();
                    return;
                }
            };
        if let Err(error) = settings.validate() {
            self.settings_status = format!("✗ {error}");
            cx.notify();
            return;
        }
        if self.tun_starting || self.proxy_verifying {
            self.settings_status =
                "⚠ Wait for the current connection attempt before applying DNS.".into();
            cx.notify();
            return;
        }
        let previous = self.dns.clone();
        self.dns = Some(settings.clone());
        let highlighted = self.selected_node;
        self.selected_node = self.active_proxy_node;
        let applied = !self.proxy_running || self.apply_outbound_hot_swap(cx);
        self.selected_node = highlighted;
        if !applied {
            self.dns = previous;
            self.settings_status =
                "✗ DNS could not be applied. Current saved settings were retained.".into();
            cx.notify();
            return;
        }
        self.dns_draft = settings.clone();
        self.dns_form_baseline = settings;
        self.schedule_persist(cx);
        self.settings_status =
            "✓ DNS policy applied; existing connections keep their current path.".into();
        cx.notify();
    }

    /// Assemble the on-disk config from current UI state.
    pub(crate) fn snapshot_config(&self) -> AppConfig {
        AppConfig {
            listen_addr: self.listen_addr.clone(),
            listeners: self.listeners.clone(),
            socks_port: self.socks_port,
            http_port: self.http_port,
            dns: self.dns.clone(),
            ipv6_mode: self.ipv6_mode,
            tun_mtu: self.tun_mtu,
            proxy_mode: self.proxy_mode.clone(),
            nodes: self.nodes.clone(),
            active_node: self.selected_node,
            subscriptions: self.subscriptions.clone(),
            rules: sockrocket_gui::desktop_rules::for_storage(&self.rules, &self.router_rules),
            explicit_group_bindings: self.explicit_group_bindings,
            builtin_route: self.builtin_route,
            paused_device_sources: self.paused_device_sources.clone(),
            device_rule_groups: self.device_rule_groups.clone(),
            remote_rules: self.remote_rules.clone(),
            auto_system_proxy: self.auto_system_proxy,
            resume_on_launch: self.resume_on_launch,
            auto_connect: self.proxy_running || self.reconnect_pending,
            tun_was_enabled: self.tun_requested || self.tun_stop_tx.is_some(),
            health_check: self.health_check.clone(),
            // User-defined proxy groups (Groups page); members are node
            // fingerprints, so the list round-trips through restarts and
            // subscription refreshes.
            groups: self.groups.clone(),
            locale: sockrocket_gui::i18n::current_locale().id().to_string(),
            theme: current_theme().name().to_owned(),
        }
    }

    /// A highlighted row is independent of the connected exit. Restore the
    /// latter after a relaunch, while catalog edits still remap both indices.
    fn storage_snapshot(&self) -> AppConfig {
        let mut config = self.snapshot_config();
        config.active_node = self.active_proxy_node.or(self.selected_node);
        config
    }

    /// Commit user edits before returning to the event loop, so an immediate
    /// quit or elevation handoff cannot discard subscription URLs or nodes.
    pub(crate) fn schedule_persist(&mut self, cx: &mut Context<Self>) {
        self.nodes_content_generation = self.nodes_content_generation.wrapping_add(1);
        self.nodes_generation = self.nodes_generation.wrapping_add(1);
        if !self.persist_on_exit {
            return;
        }
        if let Ok(mut state) = self.share_state.write() {
            state.nodes = self.shared_nodes();
        }
        crate::persistence::enqueue(self.storage_snapshot(), self.config_watch.clone());
        if self.persistence_waiting {
            return;
        }
        self.persistence_waiting = true;
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            loop {
                let result = handle.spawn_blocking(crate::persistence::flush).await;
                let failed = !matches!(result, Ok(Ok(())));
                let done = weak
                    .update(cx, |this, cx| {
                        this.persistence_error = failed.then(|| {
                            "Changes could not be saved. Keep the app open and retry.".into()
                        });
                        let done = failed || crate::persistence::is_idle();
                        this.persistence_waiting = !done;
                        cx.notify();
                        done
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// Debounced persist: coalesces multiple rapid calls (e.g. batch latency tests)
    /// into a single disk write 500ms after the last call.
    fn schedule_metadata_persist(&mut self, cx: &mut Context<Self>) {
        // Probe completion already invalidates ordering; normalized search
        // metadata remains valid through the whole latency batch.
        if self.pending_persist {
            return; // write already queued
        }
        self.pending_persist = true;
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            handle
                .spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                })
                .await
                .ok();
            weak.update(cx, |this, _cx| {
                this.pending_persist = false;
                this.schedule_persist(_cx);
            })
            .ok();
        })
        .detach();
    }

    // === Subscription Auto-Refresh ===

    /// Refresh a single subscription: replaces its nodes (by sub_url tag) with fresh ones.
    pub(crate) fn refresh_subscription(&mut self, sub_index: usize, cx: &mut Context<Self>) {
        let Some(sub) = self.subscriptions.get(sub_index).cloned() else {
            return;
        };
        if self.refreshing_subscriptions.contains(&sub.url) {
            return; // already refreshing this one
        }
        self.refreshing_subscriptions.insert(sub.url.clone());
        cx.notify();

        let handle = self.tokio_handle.clone();
        let url = sub.url.clone();
        let revision = sub.refresh_revision.clone();
        let socks = self.subscription_proxy_addr();

        cx.spawn(async move |weak, cx| {
            let result = handle
                .spawn(async move { fetch_subscription_report_with(&sub, socks).await })
                .await;
            weak.update(cx, |this, cx| {
                this.refreshing_subscriptions.remove(&url);
                cx.notify();
                let Some(current_index) = this
                    .subscriptions
                    .iter()
                    .position(|s| s.url == url && s.refresh_revision == revision)
                else {
                    return;
                };
                let report = match result {
                    Ok(Ok(report)) if !report.nodes.is_empty() => report,
                    _ => {
                        tracing::warn!("Subscription {} refresh failed", current_index);
                        this.import_status = format!(
                            "{} · {}",
                            t("config.subscription_failed"),
                            sockrocket_gui::node_actions::subscription_name(
                                &this.subscriptions[current_index],
                                current_index
                            )
                        );
                        return;
                    }
                };
                let first_import = this.nodes.is_empty();
                let mut new_nodes = report.nodes;
                normalize_node_names(&mut new_nodes);
                let count = new_nodes.len();
                let snapshot = SubscriptionRefreshSnapshot {
                    url: url.clone(),
                    revision,
                    skipped_entries: report.skipped_entries,
                };
                snapshot.retain_unparsed_nodes(&this.nodes, &mut new_nodes);
                let retained = new_nodes.len() - count;
                let _edit = this.begin_live_catalog_edit();
                let mut config = this.snapshot_config();
                let migrations = sockrocket_core::config::dedup::refresh_with_dns_migrations(
                    &mut config,
                    vec![(url.clone(), new_nodes)],
                )
                .unwrap_or_default();
                let catalog_changed =
                    node_catalog_identity(&this.nodes) != node_catalog_identity(&config.nodes);
                let previous = this.active_proxy_node;
                if catalog_changed {
                    this.active_proxy_node = previous
                        .and_then(|i| this.nodes.get(i))
                        .and_then(|node| refreshed_node_index(node, &config.nodes, &migrations));
                    this.clear_node_indices();
                }
                // Unlike the router, the desktop supports no selection at all.
                this.selected_node = if first_import && !config.nodes.is_empty() {
                    Some(0)
                } else {
                    this.selected_node.and(config.active_node)
                };
                this.nodes = config.nodes;
                this.subscriptions = config.subscriptions;
                this.groups = config.groups;
                this.paused_device_sources = config.paused_device_sources;
                this.listeners = config.listeners;
                this.device_rule_groups = config.device_rule_groups;
                this.remote_rules = config.remote_rules;
                (this.rules, this.router_rules) =
                    sockrocket_gui::desktop_rules::split(config.rules);
                if catalog_changed && previous.is_some() {
                    this.refresh_live_catalog(cx);
                }

                this.import_status = format!(
                    "✓ {} · {} {}",
                    sockrocket_gui::node_actions::subscription_name(
                        &this.subscriptions[current_index],
                        current_index
                    ),
                    count,
                    t("nav.nodes")
                );
                if report.skipped_entries > 0 {
                    this.import_status.push_str(&format!(
                        " · {} {} · {} {}",
                        report.skipped_entries,
                        t("subscription.skipped"),
                        retained,
                        t("subscription.retained")
                    ));
                }
                this.schedule_persist(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Refresh all subscriptions that are past their refresh_interval_hours.
    pub(crate) fn check_and_refresh_stale(&mut self, cx: &mut Context<Self>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let stale: Vec<usize> = self
            .subscriptions
            .iter()
            .enumerate()
            .filter(|(_, sub)| {
                sub.refresh_interval_hours > 0 && {
                    let threshold = sub.refresh_interval_hours.saturating_mul(3600);
                    match sub.last_updated {
                        None => true,
                        Some(ts) => now.saturating_sub(ts) >= threshold,
                    }
                }
            })
            .map(|(i, _)| i)
            .collect();

        for i in stale {
            self.refresh_subscription(i, cx);
        }
    }

    pub(crate) fn start_auto_refresh(&mut self, cx: &mut Context<Self>) {
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            // Brief delay to let the UI initialize before the first refresh.
            // Must run inside the tokio runtime (via handle.spawn) because
            // gpui's own executor does not provide a tokio reactor.
            handle
                .spawn(async {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                })
                .await
                .ok();
            // Initial stale check on startup
            if let Ok(()) = weak.update(cx, |this, cx| {
                this.check_and_refresh_stale(cx);
            }) {}
            // Then check every 30 minutes
            loop {
                handle
                    .spawn(async {
                        tokio::time::sleep(std::time::Duration::from_secs(1800)).await;
                    })
                    .await
                    .ok();
                match weak.update(cx, |this, cx| {
                    this.check_and_refresh_stale(cx);
                }) {
                    Ok(_) => {}
                    Err(_) => break, // entity dropped, stop the loop
                }
            }
        })
        .detach();
    }

    // === Config File Hot-Reload ===

    /// Watch gui-state.yaml for external edits and apply them smoothly.
    /// Our own saves are suppressed via content hashing (see save_gui_state).
    pub(crate) fn start_config_watch(&mut self, cx: &mut Context<Self>) {
        let Some(path) = gui_state_path() else {
            return;
        };
        if !path.exists() {
            return;
        }
        let current = self.snapshot_config();
        // Must run inside the tokio runtime context: ConfigWatcher::spawn uses
        // tokio::spawn internally, and gpui's executor provides no reactor.
        let mut watcher = {
            let _guard = self.tokio_handle.enter();
            ConfigWatcher::spawn(&path, &current, std::time::Duration::from_millis(2500))
        };
        self.config_watch = Some(watcher.handle());
        cx.spawn(async move |weak, cx| {
            loop {
                let Some(event) = watcher.next().await else {
                    break; // watcher shut down
                };
                if weak
                    .update(cx, |this: &mut AppState, cx| {
                        this.apply_config_watch_event(event, cx);
                    })
                    .is_err()
                {
                    break; // entity dropped
                }
            }
        })
        .detach();
    }

    pub(crate) fn apply_config_watch_event(
        &mut self,
        event: ConfigWatchEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ConfigWatchEvent::ParseError(error) => {
                // Bad edit on disk: keep running with the current config.
                self.settings_status =
                    format!("⚠ Config file error (kept current settings): {}", error);
                cx.notify();
            }
            ConfigWatchEvent::Reloaded(reloaded) => {
                self.persist_on_exit = true;
                self.persistence_error = None;
                let new_config = reloaded.config;
                let restart_fields = reloaded.requires_restart;
                let theme = sockrocket_gui::appearance::theme_for(&new_config);
                if theme != current_theme() {
                    let only_theme = restart_fields.is_empty()
                        && sockrocket_gui::appearance::only_theme_changed(
                            self.snapshot_config(),
                            &new_config,
                        );
                    apply_theme(theme, cx);
                    if only_theme {
                        // Preserve live connections, pending probes and selections.
                        self.settings_status = "✓ Theme reloaded from disk".to_string();
                        cx.notify();
                        return;
                    }
                }

                // The node list is replaced wholesale: index-keyed state
                // (latency spinners/fail marks, batch checkboxes) would point
                // at the wrong rows — clear it, and restore the selection by
                // name (falling back to the file's active_node).
                let prev_selected_name = self
                    .selected_node
                    .and_then(|i| self.nodes.get(i))
                    .map(|n| n.name.clone());
                self.clear_node_indices();

                // Runtime-changeable parts take effect immediately.
                self.nodes = new_config.nodes.clone();
                self.nodes_content_generation = self.nodes_content_generation.wrapping_add(1);
                // The node list changed wholesale — invalidate the Nodes page
                // filter/sort cache (keyed on this counter).
                self.nodes_generation = self.nodes_generation.wrapping_add(1);
                self.subscriptions = new_config.subscriptions.clone();
                (self.rules, self.router_rules) =
                    sockrocket_gui::desktop_rules::split(new_config.rules.clone());
                self.explicit_group_bindings = new_config.explicit_group_bindings;
                self.builtin_route = new_config.builtin_route;
                self.paused_device_sources = new_config.paused_device_sources.clone();
                self.listeners.clone_from(&new_config.listeners);
                self.device_rule_groups = new_config.device_rule_groups.clone();
                self.remote_rules.clone_from(&new_config.remote_rules);
                self.dns = new_config.dns.clone();
                self.ipv6_mode = new_config.ipv6_mode;
                self.tun_mtu = new_config.tun_mtu;
                self.proxy_mode = new_config.proxy_mode.clone();
                self.resume_on_launch = new_config.resume_on_launch;
                self.auto_system_proxy = new_config.auto_system_proxy;
                sockrocket_gui::i18n::set_locale(sockrocket_gui::i18n::parse_locale(
                    &new_config.locale,
                ));
                if !self.auto_system_proxy {
                    self.reconcile_system_proxy(cx);
                }
                self.sync_share_state();
                self.health_check = new_config.health_check.clone();
                // External group edits apply immediately; clamp index-keyed
                // Groups page UI state against the new list.
                self.groups = new_config.groups.clone();
                if self
                    .editing_group_index
                    .is_some_and(|i| i >= self.groups.len())
                {
                    self.editing_group_index = None;
                }
                if self.group_add_open.is_some_and(|i| i >= self.groups.len()) {
                    self.group_add_open = None;
                }
                if self
                    .group_delete_armed
                    .is_some_and(|i| i >= self.groups.len())
                {
                    self.group_delete_armed = None;
                }
                self.selected_node = new_config
                    .active_node
                    .filter(|index| *index < new_config.nodes.len())
                    .or_else(|| {
                        prev_selected_name
                            .and_then(|name| self.nodes.iter().position(|n| n.name == name))
                    });

                if restart_fields.is_empty() {
                    self.settings_status = "✓ Config reloaded from disk".to_string();
                } else {
                    // Listen address/ports cannot change while listeners are
                    // bound — adopt the values for the next start and say so.
                    self.listen_addr = new_config.listen_addr.clone();
                    self.socks_port = new_config.socks_port;
                    self.http_port = new_config.http_port;
                    self.settings_status = format!(
                        "⚠ {} changed in config file — restart proxy to apply",
                        restart_fields.join(", ")
                    );
                }

                if self.proxy_running {
                    // Keep the actually bound ports until the next restart. Apply
                    // the new catalog now so an old index never points at a new row.
                    self.active_proxy_node = self.selected_node;
                    self.refresh_live_catalog(cx);
                }
                cx.notify();
            }
        }
    }

    // === Health Check Settings ===

    pub(crate) fn toggle_health_check(&mut self, cx: &mut Context<Self>) {
        self.health_check.enabled = !self.health_check.enabled;
        self.health_config_changed(cx);
    }

    pub(crate) fn toggle_health_auto_switch(&mut self, cx: &mut Context<Self>) {
        self.health_check.auto_switch = !self.health_check.auto_switch;
        self.health_config_changed(cx);
    }

    pub(crate) fn cycle_health_interval(&mut self, cx: &mut Context<Self>) {
        const VALUES: [u64; 4] = [30, 60, 120, 300];
        let current = self.health_check.interval_secs;
        let next = VALUES
            .iter()
            .copied()
            .find(|v| *v > current)
            .unwrap_or(VALUES[0]);
        self.health_check.interval_secs = next;
        self.health_config_changed(cx);
    }

    pub(crate) fn cycle_health_threshold(&mut self, cx: &mut Context<Self>) {
        const VALUES: [u32; 4] = [1, 2, 3, 5];
        let current = self.health_check.failure_threshold;
        let next = VALUES
            .iter()
            .copied()
            .find(|v| *v > current)
            .unwrap_or(VALUES[0]);
        self.health_check.failure_threshold = next;
        self.health_config_changed(cx);
    }

    fn send_health_policy(&self, index: Option<usize>) -> bool {
        let (Some(live), Some(tx)) = (&self.proxy_swappable, &self.proxy_health_tx) else {
            return false;
        };
        let setup =
            (self.health_check.enabled && self.proxy_mode != ProxyMode::Direct).then(|| {
                HealthCheckSetup::for_live_proxy(
                    self.health_check.clone(),
                    self.nodes.clone(),
                    index,
                    live.clone(),
                )
            });
        tx.send(setup).is_ok()
    }

    pub(crate) fn health_config_changed(&mut self, cx: &mut Context<Self>) {
        self.health_status.clear();
        if self.proxy_running && !self.send_health_policy(self.active_proxy_node) {
            self.restart_proxy_with_current_state(cx);
        }
        self.schedule_persist(cx);
        cx.notify();
    }
}

// === Render ===

impl Render for AppState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("app-root")
            .key_context("AppState")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_APP()))
            .font(ui_font())
            .text_color(rgb(TEXT_PRIMARY()))
            .on_action(cx.listener(|this, _: &ToggleProxy, _, cx| {
                this.toggle_proxy(cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToHome, _, cx| {
                this.set_view(ActiveView::Home, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToNodes, _, cx| {
                this.set_view(ActiveView::Nodes, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToConfig, _, cx| {
                this.set_view(ActiveView::Config, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToGroups, _, cx| {
                this.set_view(ActiveView::Groups, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToConnections, _, cx| {
                this.set_view(ActiveView::Connections, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToRules, _, cx| {
                this.set_view(ActiveView::Rules, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToLogs, _, cx| {
                this.set_view(ActiveView::Logs, cx);
            }))
            .on_action(cx.listener(|this, _: &SwitchToSettings, _, cx| {
                this.set_view(ActiveView::Settings, cx);
            }))
            .on_action(cx.listener(|this, _: &TestAllLatency, _, cx| {
                this.test_all_latency(cx);
            }))
            .on_action(cx.listener(|this, _: &CycleProxyMode, _, cx| {
                this.cycle_proxy_mode(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseCommandPalette, _, cx| {
                this.close_palette(cx);
            }))
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| {
                this.palette_move(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| {
                this.palette_move(1, cx);
            }))
            .child(self.render_titlebar(window, cx))
            .when(self.persistence_error.is_some(), |root| {
                root.child(
                    div()
                        .px_4()
                        .py_2()
                        .bg(rgba(with_alpha(DANGER(), 0x18)))
                        .text_color(rgb(DANGER()))
                        .child(self.persistence_error.clone().unwrap_or_default()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(self.render_sidebar(cx))
                    .child(self.render_content(window, cx)),
            )
            .child(self.render_statusbar(cx))
            // Ctrl+K command palette overlay (top-most layer)
            .child(self.render_palette(cx))
    }
}

// === Content Router ===

impl AppState {
    pub(crate) fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_view.clone();
        // v2: content-area p-4; dashboard centered max-w-4xl, settings max-w-2xl,
        // every other page fills the width. Nodes/Connections/Logs fill the
        // viewport height so their tables scroll internally.
        // Only centered pages constrain their width (v2: dashboard max-w-4xl,
        // settings max-w-2xl); other pages fill the width. An f32::MAX max_w
        // here breaks flex shrink, so it is applied conditionally instead.
        let centered = matches!(active, ActiveView::Home | ActiveView::Settings);
        // The Nodes table is virtualized (uniform_list) and scrolls
        // internally, which requires a definite height. Children of a
        // page-level scroll container get unbounded height and the list
        // collapses to zero rows — so the Nodes page opts out of page
        // scrolling. (Other table pages size to content + page-scroll.)
        let virtualized_page = matches!(active, ActiveView::Nodes);
        let max_w = match active {
            ActiveView::Home => px(760.0),
            ActiveView::Settings => px(760.0),
            _ => px(0.0),
        };
        div()
            .id("main-content")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_x_hidden()
            .when(!virtualized_page, |d| d.overflow_y_scroll())
            .when(virtualized_page, |d| d.overflow_y_hidden())
            .px(px(28.0))
            .py(px(24.0))
            .bg(rgb(BG_APP()))
            .child(
                div()
                    .w_full()
                    .when(centered, |d| d.max_w(max_w).mx_auto())
                    // Full-height pages scroll their inner lists instead of
                    // scrolling the whole page.
                    .when(
                        matches!(
                            active,
                            ActiveView::Home
                                | ActiveView::Nodes
                                | ActiveView::Connections
                                | ActiveView::Logs
                        ),
                        |d| d.h_full(),
                    )
                    .child(match active {
                        ActiveView::Home => self.render_home(cx).into_any_element(),
                        ActiveView::Nodes => self.render_nodes(window, cx).into_any_element(),
                        ActiveView::Groups => self.render_groups(cx).into_any_element(),
                        ActiveView::Connections => self.render_connections(cx).into_any_element(),
                        ActiveView::Config => self.render_config(cx).into_any_element(),
                        ActiveView::Rules => self.render_rules(cx).into_any_element(),
                        ActiveView::Settings => self.render_settings(cx).into_any_element(),
                        ActiveView::Logs => self.render_logs(cx).into_any_element(),
                    }),
            )
    }
}

// === Shared view helpers (used by multiple pages) ===

impl AppState {
    /// Page header title (large, Settings-style).
    pub(crate) fn page_header(&self, title: &str) -> Div {
        div().pb_2().mb_1().child(
            div()
                .text_size(px(LARGE_TITLE))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(TEXT_PRIMARY()))
                .child(title.to_string()),
        )
    }

    /// Page header with icon + subtitle (no heavy bordered badge).
    pub(crate) fn page_header_v3(
        &self,
        icon_path: &str,
        icon_color: u32,
        title: &str,
        subtitle: &str,
    ) -> Div {
        div()
            .pb_2()
            .mb_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(
                div()
                    .w(px(36.0))
                    .h(px(36.0))
                    .rounded(px(9.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgba(with_alpha(icon_color, 0x22)))
                    .child(
                        Icon::empty()
                            .path(SharedString::from(icon_path.to_string()))
                            .with_size(ComponentSize::Size(px(18.0)))
                            .text_color(rgb(icon_color)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(LARGE_TITLE))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT_PRIMARY()))
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(SMALL))
                            .text_color(rgb(TEXT_SECONDARY()))
                            .child(subtitle.to_string()),
                    ),
            )
    }
}

// === Subscription management (Config page actions) ===

impl AppState {
    /// Arm inline rename for the subscription at `index` (Config list).
    pub(crate) fn begin_sub_rename(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sub) = self.subscriptions.get(index) else {
            return;
        };
        let name = sub.name.clone();
        self.editing_sub_index = Some(index);
        self.sub_rename_input.update(cx, |s, cx| {
            s.set_value(name, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Confirm inline subscription rename from `sub_rename_input`.
    pub(crate) fn confirm_sub_rename(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.editing_sub_index else {
            return;
        };
        let new_name = self.sub_rename_input.read(cx).value().trim().to_string();
        if new_name.is_empty() {
            self.import_status = sockrocket_gui::i18n::t("subs.rename.empty").to_string();
            cx.notify();
            return;
        }
        if let Some(sub) = self.subscriptions.get_mut(index) {
            sub.name = new_name;
            self.import_status = sockrocket_gui::i18n::t("subs.rename.ok").to_string();
            self.schedule_persist(cx);
        }
        self.editing_sub_index = None;
        cx.notify();
    }

    pub(crate) fn cancel_sub_rename(&mut self, cx: &mut Context<Self>) {
        self.editing_sub_index = None;
        cx.notify();
    }

    pub(crate) fn delete_subscription(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.subscriptions.len() {
            return;
        }
        let url = self.subscriptions[index].url.clone();
        if self.editing_sub_index == Some(index) {
            self.editing_sub_index = None;
        } else if let Some(edit) = self.editing_sub_index
            && edit > index
        {
            self.editing_sub_index = Some(edit - 1);
        }

        let _edit = self.begin_live_catalog_edit();
        let mut config = self.snapshot_config();
        sockrocket_core::config::dedup::remove_subscription_nodes(&mut config, &url);
        let previous = self.active_proxy_node;
        self.active_proxy_node = previous
            .and_then(|i| self.nodes.get(i))
            .and_then(|node| refreshed_node_index(node, &config.nodes, &Default::default()));
        self.selected_node = config.active_node;
        self.nodes = config.nodes;
        self.subscriptions = config.subscriptions;
        self.clear_node_indices();
        if previous.is_some() {
            self.refresh_live_catalog(cx);
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Cycle through common refresh intervals: 24h → 12h → 6h → off (0) → 24h
    pub(crate) fn cycle_refresh_interval(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(sub) = self.subscriptions.get_mut(index) {
            sub.refresh_interval_hours = match sub.refresh_interval_hours {
                0 => 1,
                1 => 2,
                2 => 6,
                6 => 12,
                12 => 24,
                _ => 0, // 24 or any custom → Off
            };
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn format_last_updated(ts: Option<u64>) -> String {
        let Some(ts) = ts else {
            return "Never".to_string();
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let age = now.saturating_sub(ts);
        if age < 60 {
            "Just now".to_string()
        } else if age < 3600 {
            format!("{}m ago", age / 60)
        } else if age < 86400 {
            format!("{}h ago", age / 3600)
        } else {
            format!("{}d ago", age / 86400)
        }
    }
}

// === Rule actions (Rules page business logic) ===

/// Assign descending priorities from list order so evaluation matches the
/// on-screen ranking after ↑↓ moves (higher list = higher priority).
fn normalize_rule_priorities(rules: &mut [RoutingRule]) {
    let n = rules.len() as i32;
    for (i, r) in rules.iter_mut().enumerate() {
        r.priority = n - i as i32;
    }
}

/// Dump a group as Clash `TYPE,pattern,TARGET` lines for the batch editor.
/// Returns `(text, preferred_type, preferred_target)`.
fn format_group_batch_lines(rules: &[RoutingRule], group: &str) -> (String, String, String) {
    let members: Vec<&RoutingRule> = rules
        .iter()
        .filter(|r| same_rule_group(&r.group, group))
        .collect();
    if members.is_empty() {
        return (String::new(), "domain-suffix".into(), "proxy".into());
    }
    let first = members[0];
    let text = members
        .iter()
        .map(|r| format_rule_clash_line(r))
        .collect::<Vec<_>>()
        .join("\n");
    (text, first.rule_type.clone(), first.target.clone())
}

fn lines_look_clash_typed(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .any(|l| {
            let head = l.split([',', ' ', ':']).next().unwrap_or("");
            matches!(
                head.to_ascii_uppercase().as_str(),
                "SOURCE"
                    | "DOMAIN"
                    | "DOMAIN-SET"
                    | "DOMAIN-SUFFIX"
                    | "DOMAIN-KEYWORD"
                    | "IP-CIDR"
                    | "GEOIP"
                    | "DST-PORT"
                    | "PORT"
                    | "MATCH"
                    | "FINAL"
            )
        })
}

pub(crate) fn rule_type_placeholder_key(rule_type: &str, bulk: bool) -> &'static str {
    if bulk {
        return "rules.ph.bulk.clash";
    }
    match rule_type {
        "domain" => "rules.ph.domain",
        "domain-keyword" => "rules.ph.domain-keyword",
        "ip-cidr" => "rules.ph.ip-cidr",
        "geoip" => "rules.ph.geoip",
        "dst-port" | "port" => "rules.ph.dst-port",
        "match" | "final" => "rules.ph.match",
        _ => "rules.ph.domain-suffix",
    }
}

impl AppState {
    pub(crate) fn select_rule_type(
        &mut self,
        rule_type: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rule_type_sel = rule_type.to_string();
        let single_ph =
            sockrocket_gui::i18n::t(rule_type_placeholder_key(rule_type, false)).to_string();
        self.rule_pattern_input.update(cx, |state, cx| {
            state.set_placeholder(single_ph, window, cx);
        });
        let bulk_ph = sockrocket_gui::i18n::t("rules.ph.bulk.clash").to_string();
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_placeholder(bulk_ph, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn add_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rule_type = self.rule_type_sel.clone();
        let group = self.rule_group_input.read(cx).value().trim().to_string();
        let target = self.rule_target_sel.clone();
        let priority = self
            .rule_priority_input
            .read(cx)
            .value()
            .trim()
            .parse::<i32>()
            .unwrap_or(0);

        // Update one rule inside its group.
        if let Some(edit_idx) = self.editing_rule_index.take() {
            let pattern_raw = self.rule_pattern_input.read(cx).value();
            if pattern_raw.trim().is_empty() && !matches!(rule_type.as_str(), "match" | "final") {
                self.editing_rule_index = Some(edit_idx);
                self.rules_status = "⚠ 请填写规则内容".to_string();
                cx.notify();
                return;
            }
            let pattern = pattern_raw.trim().to_string();
            let group = self
                .rules
                .get(edit_idx)
                .map(|r| r.group.trim().to_string())
                .unwrap_or(group);
            let enabled = self.rules.get(edit_idx).map(|r| r.enabled).unwrap_or(true);
            let pattern_for_build = if matches!(rule_type.as_str(), "match" | "final") {
                "*"
            } else {
                pattern.as_str()
            };
            let typ = if matches!(rule_type.as_str(), "final") {
                "match"
            } else {
                rule_type.as_str()
            };
            let mut new_rule = match make_typed_rule(typ, pattern_for_build, &target, &group) {
                Ok(rule) => rule,
                Err(msg) => {
                    self.editing_rule_index = Some(edit_idx);
                    self.rules_status = format!("✗ {msg}");
                    cx.notify();
                    return;
                }
            };
            new_rule.source = self
                .rules
                .get(edit_idx)
                .map(|r| r.source.clone())
                .unwrap_or_default();
            new_rule.enabled = enabled;
            new_rule.priority = priority;
            if self.reject_rule_conflict(&new_rule, Some(edit_idx), cx) {
                self.editing_rule_index = Some(edit_idx);
                return;
            }
            if let Some(old) = self.rules.get_mut(edit_idx) {
                // Saving an unchanged form must not detach a remote rule.
                if old.group == new_rule.group
                    && old.rule_type == new_rule.rule_type
                    && old.pattern == new_rule.pattern
                    && old.target == new_rule.target
                    && old.enabled == new_rule.enabled
                    && old.priority == new_rule.priority
                {
                    new_rule.remote_id = old.remote_id;
                }
                *old = new_rule;
            } else {
                self.rules.push(new_rule);
            }
            self.clear_rule_pattern_fields(window, cx);
            self.rules_collapsed_groups.remove(&group);
            self.finish_rule_mutation(sockrocket_gui::i18n::t("rules.status.saved"), cx);
            return;
        }

        // Single-rule composer (Mac: add one row to a group, stay open for more).
        if let Some(group) = self.adding_rule_group.clone() {
            self.save_composer_rule(&group, window, cx);
            return;
        }

        if group.is_empty() {
            self.rules_status = "⚠ 请先选择或填写分组，再添加规则".into();
            cx.notify();
            return;
        }

        let batch_text = self.rule_batch_input.read(cx).value().to_string();
        let line_count = batch_text
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#')
            })
            .count();

        // FINAL catch-all
        if matches!(rule_type.as_str(), "match" | "final") {
            self.add_final_rule(&group, &target, priority, cx);
            return;
        }

        // Multi-line paste, or Clash `TYPE,pattern,TARGET` — unified parser.
        if line_count > 1 || lines_look_clash_typed(&batch_text) {
            let parsed = parse_batch_rules_in_group(&batch_text, &target, &group);
            if parsed.rules.iter().any(|rule| !rule.source.is_empty()) {
                self.rules_status = "按设备匹配的规则请在梅林路由器中编辑".into();
                cx.notify();
                return;
            }
            if parsed.rules.is_empty() {
                let msg = parsed
                    .errors
                    .first()
                    .map(|e| format!("✗ 第 {} 行: {}", e.line, e.message))
                    .unwrap_or_else(|| "✗ 没有有效规则".into());
                self.rules_status = msg;
                cx.notify();
                return;
            }
            let mut incoming = parsed.rules;
            for r in &mut incoming {
                r.priority = priority;
                if r.group.is_empty() {
                    r.group = group.clone();
                }
            }
            if conflicting_final_groups(&self.rules, &incoming) {
                self.rules_status = "⚠ FINAL 规则已存在".into();
                cx.notify();
                return;
            }
            let err_n = parsed.errors.len();
            let conflict = if self.rule_batch_replace {
                BatchConflict::Replace
            } else {
                BatchConflict::Skip
            };
            let stats = merge_batch_rules(&mut self.rules, incoming, conflict);
            self.rules_collapsed_groups.remove(&group);
            self.rule_batch_input.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.focus(window, cx);
            });
            let mut msg = format!(
                "✓ 已添加 {} 条，替换 {} 条，跳过重复 {} 条",
                stats.added, stats.replaced, stats.skipped
            );
            if err_n > 0 {
                msg.push_str(&format!("，{err_n} 行无效"));
            }
            self.finish_rule_import(stats, msg, cx);
            return;
        }

        let pattern = batch_text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("")
            .to_string();
        if pattern.is_empty() {
            self.rules_status = "⚠ 填写规则，格式 TYPE,内容,动作".into();
            cx.notify();
            return;
        }

        let mut new_rule = match make_typed_rule(&rule_type, &pattern, &target, &group) {
            Ok(r) => r,
            Err(msg) => {
                self.rules_status = format!("✗ {msg}");
                cx.notify();
                return;
            }
        };
        new_rule.priority = priority;

        if self.reject_rule_conflict(&new_rule, None, cx) {
            return;
        }

        let shown = format!("{} → {}", new_rule.pattern, new_rule.target);
        let insert_at = self
            .rules
            .iter()
            .position(|r| r.priority <= priority)
            .unwrap_or(self.rules.len());
        self.rules.insert(insert_at, new_rule);
        self.rules_collapsed_groups.remove(&group);
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        self.finish_rule_mutation(&format!("✓ 已添加 {shown}"), cx);
    }

    fn add_final_rule(
        &mut self,
        group: &str,
        target: &str,
        priority: i32,
        cx: &mut Context<Self>,
    ) -> bool {
        let rule = RoutingRule {
            remote_id: None,
            source: String::new(),
            name: String::new(),
            group: group.to_string(),
            rule_type: "match".into(),
            pattern: "*".into(),
            target: target.trim().to_string(),
            enabled: true,
            priority,
        };
        if self.reject_rule_conflict(&rule, None, cx) {
            return false;
        }
        self.rules.push(rule);
        self.rules_collapsed_groups.remove(group);
        self.finish_rule_mutation(sockrocket_gui::i18n::t("rules.status.added_match"), cx);
        true
    }

    fn reject_rule_conflict(
        &mut self,
        rule: &RoutingRule,
        edited: Option<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(existing) = conflicting_rule(&self.rules, rule, edited) else {
            return false;
        };
        self.rules_status = match existing.rule_type.as_str() {
            "match" | "final" => "⚠ FINAL 规则已存在".into(),
            "domain-set" => "⚠ 本组的域名集合已包含相同的匹配规则".into(),
            _ => format!(
                "⚠ 本组已存在：{} {} → {}",
                existing.rule_type, existing.pattern, existing.target
            ),
        };
        cx.notify();
        true
    }

    fn prune_rule_group_links(&mut self) {
        self.remote_rules.retain(|list| {
            self.rules.iter().any(|rule| {
                rule.is_global_destination() && same_rule_group(&rule.group, &list.group)
            })
        });
        self.device_rule_groups.retain(|link| {
            self.rules
                .iter()
                .chain(self.router_rules.iter().map(|(_, r)| r))
                .any(|rule| rule.group.trim() == link.group)
        });
    }

    fn finish_rule_import(&mut self, stats: BatchMergeStats, msg: String, cx: &mut Context<Self>) {
        if stats.added == 0 && stats.replaced == 0 {
            self.rules_status = msg;
            self.schedule_rules_status_clear(cx);
            cx.notify();
            return;
        }
        self.finish_rule_mutation(&msg, cx);
    }

    fn finish_rule_mutation(&mut self, msg: &str, cx: &mut Context<Self>) {
        self.prune_rule_group_links();
        self.rules_status = if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            format!(
                "{}{}",
                msg,
                sockrocket_gui::i18n::t("rules.status.reloaded")
            )
        } else {
            msg.to_string()
        };
        // Persist immediately so a rule add is never lost to debounce.
        self.pending_persist = false;
        self.schedule_persist(cx);
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.refresh_live_catalog(cx);
        }
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    fn schedule_rules_status_clear(&mut self, cx: &mut Context<Self>) {
        let handle = self.tokio_handle.clone();
        let expected = self.rules_status.clone();
        cx.spawn(async move |weak, cx| {
            handle
                .spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(2800)).await;
                })
                .await
                .ok();
            weak.update(cx, |this, cx| {
                if this.rules_status == expected {
                    this.rules_status.clear();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn clear_rule_pattern_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rule_pattern_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.rules_show_batch = false;
    }

    pub(crate) fn start_edit_rule(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.rules.len() {
            return;
        }
        let rule = self.rules[index].clone();
        self.rule_target_sel = rule.target.clone();
        self.rule_group_input.update(cx, |state, cx| {
            state.set_value(rule.group.clone(), window, cx);
        });
        self.rule_pattern_input.update(cx, |state, cx| {
            state.set_value(rule.pattern.clone(), window, cx);
        });
        // Editing always uses the single-line field.
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        let pri = rule.priority.to_string();
        self.rule_priority_input.update(cx, |state, cx| {
            state.set_value(pri, window, cx);
        });
        self.editing_rule_index = Some(index);
        self.editing_group = None;
        self.adding_rule_group = None;
        self.batch_edit_group = None;
        self.rule_menu = None;
        self.rules_show_batch = false;
        self.rules_collapsed_groups.remove(&rule.group);
        self.select_rule_type(&rule.rule_type, window, cx);
        self.rule_pattern_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
        let label = if rule.group.trim().is_empty() {
            sockrocket_gui::i18n::t("rules.group.ungrouped").to_string()
        } else {
            rule.group.trim().to_string()
        };
        let shown = if matches!(rule.rule_type.as_str(), "match" | "final") {
            sockrocket_gui::i18n::t("rules.kind.match").to_string()
        } else {
            rule.pattern.clone()
        };
        self.rules_status = format!(
            "{}「{label}」· {shown}",
            sockrocket_gui::i18n::t("rules.status.editing")
        );
        cx.notify();
    }

    /// Open the single-rule composer at the bottom of a group (Mac: Add).
    pub(crate) fn begin_add_in_group(
        &mut self,
        group: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_rule_index = None;
        self.editing_group = None;
        self.batch_edit_group = None;
        self.rules_new_group_open = false;
        self.rule_menu = None;
        self.rules_collapsed_groups.remove(group);
        self.adding_rule_group = Some(group.to_string());
        self.rule_target_sel = "proxy".into();
        self.select_rule_type("domain-suffix", window, cx);
        self.rule_pattern_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        let label = if group.trim().is_empty() {
            sockrocket_gui::i18n::t("rules.group.ungrouped").to_string()
        } else {
            group.to_string()
        };
        self.rules_status = format!(
            "{}「{label}」",
            sockrocket_gui::i18n::t("rules.status.adding")
        );
        cx.notify();
    }

    /// Persist one rule from the pattern composer into `group`, keep composer open.
    fn save_composer_rule(&mut self, group: &str, window: &mut Window, cx: &mut Context<Self>) {
        let rule_type = self.rule_type_sel.clone();
        let target = self.rule_target_sel.clone();
        let priority = self
            .rule_priority_input
            .read(cx)
            .value()
            .trim()
            .parse::<i32>()
            .unwrap_or(0);

        if matches!(rule_type.as_str(), "match" | "final") {
            if self.add_final_rule(group, &target, priority, cx) {
                self.rule_pattern_input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                    state.focus(window, cx);
                });
            }
            return;
        }

        let pattern = self.rule_pattern_input.read(cx).value().trim().to_string();
        if pattern.is_empty() {
            self.rules_status = "⚠ 请填写规则内容".into();
            cx.notify();
            return;
        }

        let mut new_rule = match make_typed_rule(&rule_type, &pattern, &target, group) {
            Ok(r) => r,
            Err(msg) => {
                self.rules_status = format!("✗ {msg}");
                cx.notify();
                return;
            }
        };
        new_rule.priority = priority;

        if self.reject_rule_conflict(&new_rule, None, cx) {
            return;
        }

        let shown = format!("{} → {}", new_rule.pattern, new_rule.target);
        let insert_at = self
            .rules
            .iter()
            .position(|r| r.priority <= priority)
            .unwrap_or(self.rules.len());
        self.rules.insert(insert_at, new_rule);
        self.rules_collapsed_groups.remove(group);
        self.rule_pattern_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        self.finish_rule_mutation(&format!("✓ 已添加 {shown}"), cx);
    }

    pub(crate) fn cancel_edit_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_rule_index = None;
        self.editing_group = None;
        self.adding_rule_group = None;
        self.batch_edit_group = None;
        self.rule_menu = None;
        self.rules_status = String::new();
        self.clear_rule_pattern_fields(window, cx);
        let t = self.rule_type_sel.clone();
        self.select_rule_type(&t, window, cx);
        cx.notify();
    }

    /// Open a group's rules as one-per-line text for batch write / edit.
    pub(crate) fn begin_batch_edit_group(
        &mut self,
        group: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_rule_index = None;
        self.editing_group = None;
        self.adding_rule_group = None;
        self.rules_new_group_open = false;
        self.rule_menu = None;
        self.rules_collapsed_groups.remove(group);

        let (text, typ, target) = format_group_batch_lines(&self.rules, group);
        self.batch_edit_group = Some(group.to_string());
        self.rule_target_sel = target;
        self.select_rule_type(&typ, window, cx);
        self.rule_batch_input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.focus(window, cx);
        });
        let label = if group.is_empty() {
            sockrocket_gui::i18n::t("rules.group.ungrouped").to_string()
        } else {
            group.to_string()
        };
        self.rules_status = format!(
            "{}「{label}」· {}",
            sockrocket_gui::i18n::t("rules.status.batch"),
            sockrocket_gui::i18n::t("rules.batch.hint")
        );
        cx.notify();
    }

    /// Parse the batch text box and replace the whole group.
    pub(crate) fn save_batch_edit_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(group) = self.batch_edit_group.clone() else {
            self.add_rule(window, cx);
            return;
        };
        let text = self.rule_batch_input.read(cx).value().to_string();
        let target = self.rule_target_sel.clone();
        let parsed = parse_batch_rules_in_group(&text, &target, &group);
        if parsed.rules.iter().any(|rule| !rule.source.is_empty()) {
            self.rules_status = "按设备匹配的规则请在梅林路由器中编辑".into();
            cx.notify();
            return;
        }
        if let Some(error) = parsed.errors.first() {
            self.rules_status =
                format!("✗ 第 {} 行：{}；未保存任何更改", error.line, error.message);
            cx.notify();
            return;
        }
        if parsed.rules.is_empty() {
            let msg = parsed
                .errors
                .first()
                .map(|e| format!("✗ 第 {} 行: {}", e.line, e.message))
                .unwrap_or_else(|| sockrocket_gui::i18n::t("rules.status.batch_empty").into());
            self.rules_status = msg;
            cx.notify();
            return;
        }
        let mut incoming = parsed.rules;
        for r in &mut incoming {
            r.group = group.clone();
        }
        if conflicting_final_groups(&self.rules, &incoming) {
            self.rules_status = "⚠ FINAL 规则已存在".into();
            cx.notify();
            return;
        }
        let total = incoming.len();
        let n = match save_rule_group_edits(&mut self.rules, &group, incoming, |_| true, None, None)
        {
            Ok(n) => n,
            Err(msg) => {
                self.rules_status = format!("✗ {msg}");
                cx.notify();
                return;
            }
        };
        self.batch_edit_group = None;
        self.clear_rule_pattern_fields(window, cx);
        let msg = if n < total {
            format!("✓ 已保存 {n} 条，跳过重复 {} 条", total - n)
        } else {
            format!("✓ 已保存 {n} 条")
        };
        self.finish_rule_mutation(&msg, cx);
    }

    pub(crate) fn delete_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.rules.len() {
            return;
        }
        if self.editing_rule_index == Some(index) {
            self.editing_rule_index = None;
        } else if let Some(edit) = self.editing_rule_index
            && edit > index
        {
            self.editing_rule_index = Some(edit - 1);
        }
        self.rules.remove(index);
        self.prune_rule_group_links();
        self.rules_status = sockrocket_gui::i18n::t("rules.status.removed").to_string();
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.rules_status
                .push_str(sockrocket_gui::i18n::t("rules.status.reloaded"));
            self.refresh_live_catalog(cx);
        }
        self.pending_persist = false;
        self.schedule_persist(cx);
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    /// Kept for callers / palette; China Direct is now the automatic system
    /// layer after exceptions, so this replaces the list with an explicit copy
    /// of common CN rules (legacy shortcut).
    #[allow(dead_code)]
    pub(crate) fn load_china_rules(&mut self, cx: &mut Context<Self>) {
        // Add the built-in China direct ruleset as explicit rules
        let china_rules = vec![
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "geoip".into(),
                pattern: "CN".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "cn".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "baidu.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "qq.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "taobao.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "aliyun.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "jd.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "163.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "bilibili.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "domain-suffix".into(),
                pattern: "zhihu.com".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "ip-cidr".into(),
                pattern: "10.0.0.0/8".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "ip-cidr".into(),
                pattern: "172.16.0.0/12".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "ip-cidr".into(),
                pattern: "192.168.0.0/16".into(),
                target: "direct".into(),
                enabled: true,
                priority: 0,
            },
            RoutingRule {
                remote_id: None,
                source: String::new(),
                name: String::new(),
                group: String::new(),
                rule_type: "match".into(),
                pattern: "*".into(),
                target: "proxy".into(),
                enabled: true,
                priority: 0,
            },
        ];
        self.rules = china_rules;
        self.prune_rule_group_links();
        normalize_rule_priorities(&mut self.rules);
        self.rules_status = if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            "✓ China Direct preset loaded. Rule mode updated.".to_string()
        } else {
            "✓ China Direct preset loaded (geoip:CN uses built-in mainland CIDRs)".to_string()
        };
        self.schedule_persist(cx);
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.refresh_live_catalog(cx);
        }
        cx.notify();
    }

    pub(crate) fn clear_rules(&mut self, cx: &mut Context<Self>) {
        self.rules.clear();
        self.prune_rule_group_links();
        self.adding_rule_group = None;
        self.editing_rule_index = None;
        self.rules_status = sockrocket_gui::i18n::t("rules.status.cleared").to_string();
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.rules_status
                .push_str(sockrocket_gui::i18n::t("rules.status.reloaded"));
            self.refresh_live_catalog(cx);
        }
        self.pending_persist = false;
        self.schedule_persist(cx);
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    /// Copy current custom rules to the clipboard in re-importable form.
    pub(crate) fn export_rules_to_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.rules.is_empty() {
            self.rules_status = sockrocket_gui::i18n::t("rules.status.export_empty").into();
            cx.notify();
            return;
        }
        let text = format_rules_export(&self.rules);
        let n = self.rules.len();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.rules_status = format!("{} {n}", sockrocket_gui::i18n::t("rules.status.exported"));
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    /// Apply a built-in scene template into the exception list (skip duplicates).
    pub(crate) fn apply_rule_scene(&mut self, scene_id: &str, cx: &mut Context<Self>) {
        let Some(scene) = rule_scene_by_id(scene_id) else {
            self.rules_status = format!("✗ Unknown scene '{scene_id}'");
            cx.notify();
            return;
        };
        let group_label = sockrocket_gui::i18n::t(scene.title_key).to_string();
        let incoming = scene.rules_in_group(&group_label);
        let n = incoming.len();
        let stats = merge_batch_rules(&mut self.rules, incoming, BatchConflict::Skip);
        self.rules_collapsed_groups.remove(&group_label);
        let base = format!(
            "✓ 「{group_label}」+{} / {n}（跳过 {}）",
            stats.added, stats.skipped
        );
        self.finish_rule_import(stats, base, cx);
    }

    pub(crate) fn toggle_rule_group_collapsed(&mut self, group: &str, cx: &mut Context<Self>) {
        let key = group.to_string();
        if !self.rules_collapsed_groups.insert(key.clone()) {
            self.rules_collapsed_groups.remove(&key);
        }
        cx.notify();
    }

    pub(crate) fn set_rule_group_enabled(
        &mut self,
        group: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let g = group.trim();
        for r in &mut self.rules {
            let same = if g.is_empty() {
                r.group.trim().is_empty()
            } else {
                r.group.trim() == g
            };
            if same {
                r.enabled = enabled;
            }
        }
        let label = if g.is_empty() {
            sockrocket_gui::i18n::t("rules.group.ungrouped")
        } else {
            g
        };
        self.rules_status = format!(
            "✓ {}「{label}」",
            if enabled {
                sockrocket_gui::i18n::t("rules.status.group_on")
            } else {
                sockrocket_gui::i18n::t("rules.status.group_off")
            }
        );
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.rules_status
                .push_str(sockrocket_gui::i18n::t("rules.status.reloaded"));
            self.refresh_live_catalog(cx);
        }
        self.pending_persist = false;
        self.schedule_persist(cx);
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    pub(crate) fn set_rule_group_outlet(
        &mut self,
        group: &str,
        outlet: &str,
        cx: &mut Context<Self>,
    ) {
        self.rule_outlet_open = None;
        let all = !self
            .rules
            .iter()
            .any(|r| same_rule_group(&r.group, group) && is_proxy_target(&r.target));
        let changed = match assign_group_outlet(&mut self.rules, group, outlet) {
            Ok(changed) => changed,
            Err(_) => {
                self.rules_status =
                    sockrocket_gui::i18n::t("rules.group.outlet_invalid").to_string();
                cx.notify();
                return;
            }
        };
        if changed == 0 {
            cx.notify();
            return;
        }
        for list in &mut self.remote_rules {
            if same_rule_group(&list.group, group) && (all || is_proxy_target(&list.target)) {
                list.target = outlet.to_owned();
            }
        }
        let label = if group.trim().is_empty() {
            sockrocket_gui::i18n::t("rules.group.ungrouped")
        } else {
            group.trim()
        };
        self.rules_status = format!(
            "✓ {}「{label}」",
            sockrocket_gui::i18n::t("rules.status.group_outlet")
        );
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.rules_status
                .push_str(sockrocket_gui::i18n::t("rules.status.reloaded"));
            self.refresh_live_catalog(cx);
        }
        self.pending_persist = false;
        self.schedule_persist(cx);
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }

    pub(crate) fn delete_rule_group(&mut self, group: &str, cx: &mut Context<Self>) {
        let g = group.trim().to_string();
        let before = self.rules.len();
        self.rules.retain(|r| {
            if g.is_empty() {
                !r.group.trim().is_empty()
            } else {
                r.group.trim() != g
            }
        });
        self.prune_rule_group_links();
        let removed = before - self.rules.len();
        if self
            .editing_group
            .as_deref()
            .is_some_and(|editing| editing.trim() == g)
        {
            self.editing_group = None;
        }
        if self.adding_rule_group.as_deref() == Some(g.as_str()) {
            self.adding_rule_group = None;
        }
        if self.batch_edit_group.as_deref() == Some(g.as_str()) {
            self.batch_edit_group = None;
        }
        self.rules_collapsed_groups.remove(&g);
        self.rules_status = format!(
            "{} {removed}",
            sockrocket_gui::i18n::t("rules.status.group_removed")
        );
        if self.proxy_running && self.proxy_mode == ProxyMode::Rule {
            self.rules_status
                .push_str(sockrocket_gui::i18n::t("rules.status.reloaded"));
            self.refresh_live_catalog(cx);
        }
        self.pending_persist = false;
        self.schedule_persist(cx);
        self.schedule_rules_status_clear(cx);
        cx.notify();
    }
}

// === Helpers ===

pub(crate) fn format_speed(bps: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    if bps >= GB {
        format!("{:.1} GB/s", bps / GB)
    } else if bps >= MB {
        format!("{:.1} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.1} KB/s", bps / KB)
    } else {
        format!("{:.0} B/s", bps)
    }
}

/// Human-readable byte totals (KB/MB/GB), mono column friendly.
pub(crate) fn format_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let f = n as f64;
    if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else if f >= KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{} B", n)
    }
}

pub(crate) fn ui_font() -> Font {
    // Prefer San Francisco on macOS; Inter elsewhere (embedded in main.rs).
    #[cfg(target_os = "macos")]
    let mut font = font(".AppleSystemUIFont");
    #[cfg(not(target_os = "macos"))]
    let mut font = font("Inter");
    #[cfg(target_os = "macos")]
    {
        font.fallbacks = Some(FontFallbacks::from_fonts(vec![
            "SF Pro Text".to_string(),
            "Helvetica Neue".to_string(),
            "PingFang SC".to_string(),
        ]));
    }
    #[cfg(target_os = "linux")]
    {
        font.fallbacks = Some(FontFallbacks::from_fonts(vec![
            "Noto Sans CJK SC".into(),
            "WenQuanYi Micro Hei".into(),
            "DejaVu Sans".into(),
        ]));
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // Windows-only fallbacks (gpui errors on missing names).
        font.fallbacks = Some(FontFallbacks::from_fonts(vec![
            "Microsoft YaHei UI".to_string(),
            "Microsoft YaHei".to_string(),
            "DengXian".to_string(),
            "Segoe UI".to_string(),
        ]));
    }
    font
}

pub(crate) fn localized_font() -> Font {
    ui_font()
}

/// One-shot migrate of `gui-state.yaml` from a legacy Windows path
/// (`HOME/.config/sockrocket/`) into the platform-correct location when the
/// new path is missing.
fn migrate_legacy_gui_state() {
    let Some(new_path) = gui_state_path() else {
        return;
    };
    if new_path.exists() {
        return;
    }
    if let Some(parent) = new_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        candidates.push(
            home.join(".config")
                .join("sockrocket")
                .join("gui-state.yaml"),
        );
    }

    for old_path in candidates {
        if old_path == new_path || !old_path.exists() {
            continue;
        }
        match std::fs::copy(&old_path, &new_path) {
            Ok(_) => {
                tracing::info!(
                    "migrated gui-state.yaml from {} to {}",
                    old_path.display(),
                    new_path.display()
                );
                return;
            }
            Err(e) => tracing::warn!("failed to migrate gui-state.yaml: {e}"),
        }
    }
}

pub(crate) fn load_gui_state() -> Option<AppConfig> {
    migrate_legacy_gui_state();
    let path = gui_state_path()?;
    if let Err(error) = crate::config_access::ensure_readable(&path) {
        tracing::error!("Could not restore access to saved configuration: {error}");
    }
    match std::fs::read_to_string(&path)
        .ok()
        .and_then(|content| AppConfig::from_yaml_str(&content).ok())
    {
        Some(config) => Some(config),
        None => {
            tracing::error!("GUI configuration could not be loaded; trying private backup");
            let content = std::fs::read_to_string(path.with_extension("yaml.bak")).ok()?;
            AppConfig::from_yaml_str(&content).ok()
        }
    }
}

/// Restore a recorded proxy takeover only if its local listener is gone.
/// An unrecorded proxy or another running instance is left untouched.
fn recover_stale_system_proxy(_socks_port: u16, _http_port: u16) {
    if let Some(path) = proxy_journal_path()
        && let Err(error) = sockrocket_core::managed_proxy::recover_if_stale(&path)
    {
        tracing::error!("Could not recover managed system proxy: {error}");
    }
}

pub(crate) fn proxy_journal_path() -> Option<PathBuf> {
    gui_state_path().map(|path| path.with_file_name("system-proxy-owner.yaml"))
}

pub(crate) fn route_journal_path() -> Option<PathBuf> {
    gui_state_path().map(|path| path.with_file_name("tun-routes.yaml"))
}

impl Drop for AppState {
    fn drop(&mut self) {
        // Quit can race a debounced write. Flush subscriptions, URLs, and
        // nodes now so closing the window does not drop the last import.
        if self.persist_on_exit {
            self.persist_gui_state();
        }
    }
}

fn set_os_proxy(host: &str, port: u16) -> anyhow::Result<()> {
    let path = proxy_journal_path().ok_or_else(|| anyhow::anyhow!("No config directory"))?;
    ensure_network_guardian()?;
    if let Err(error) = sockrocket_core::managed_proxy::enable(&path, host, port) {
        // OS backends can fail after a partial commit. Restore any journal
        // owned by this process while the listeners are still available.
        if sockrocket_core::managed_proxy::restore(&path).is_err() {
            return Err(error.context("Proxy setup failed; recovery remains pending"));
        }
        return Err(error);
    }
    Ok(())
}

fn clear_os_proxy() -> anyhow::Result<()> {
    let path = proxy_journal_path().ok_or_else(|| anyhow::anyhow!("No config directory"))?;
    sockrocket_core::managed_proxy::restore(&path)
}

pub(crate) fn save_gui_state(
    config: &AppConfig,
    watch: Option<&ConfigWatchHandle>,
) -> anyhow::Result<()> {
    let path = gui_state_path().ok_or_else(|| anyhow::anyhow!("no GUI config directory found"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _transaction = sockrocket_core::config::storage::MutationGuard::acquire(&path)?;
    // Refuse to overwrite a file that this process could not load. In
    // particular a root-owned 0600 file must not become an empty user config.
    // If the primary is corrupt, preserve the valid backup used for recovery.
    let backup_existing = if path.exists() {
        let existing = std::fs::read_to_string(&path)?;
        if AppConfig::from_yaml_str(&existing).is_ok() {
            true
        } else {
            let backup = std::fs::read_to_string(path.with_extension("yaml.bak"))?;
            AppConfig::from_yaml_str(&backup)?;
            false
        }
    } else {
        false
    };
    let content = serde_yaml::to_string(config)?;
    sockrocket_core::config::storage::atomic_write_private(&path, &content, backup_existing)?;
    // Only suppress content that was actually committed to disk.
    if let Some(handle) = watch {
        handle.note_saved(config, config_content_hash(&content));
    }
    Ok(())
}

/// Directory holding `gui-state.yaml` and other persistent app data.
///
/// Resolution is **platform-first**:
/// - Windows -> %APPDATA% (fall back to HOME then USERPROFILE)
/// - macOS   -> ~/Library/Application Support
/// - Linux   -> $XDG_CONFIG_HOME or ~/.config
pub(crate) fn gui_state_path() -> Option<PathBuf> {
    let absolute = |key: &str| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = if cfg!(target_os = "windows") {
        absolute("APPDATA")
            .or_else(|| absolute("HOME"))
            .or_else(|| absolute("USERPROFILE").map(|p| p.join("AppData").join("Roaming")))?
    } else if cfg!(target_os = "macos") {
        absolute("HOME")?
            .join("Library")
            .join("Application Support")
    } else {
        absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|p| p.join(".config")))?
    };
    Some(base.join("sockrocket").join("gui-state.yaml"))
}

pub(crate) fn protocol_name(protocol: &ProxyProtocol) -> &'static str {
    match protocol {
        ProxyProtocol::Shadowsocks { .. } => "Shadowsocks",
        ProxyProtocol::VMess { .. } => "VMess",
        ProxyProtocol::VLess { .. } => "VLESS",
        ProxyProtocol::Tuic { .. } => "TUIC v5",
        ProxyProtocol::Trojan { .. } => "Trojan",
        ProxyProtocol::Hysteria2 { .. } => "Hysteria2",
        ProxyProtocol::AnyTls { .. } => "AnyTLS",
        ProxyProtocol::Mieru { .. } => "Mieru",
        ProxyProtocol::Wireguard { .. } => "WireGuard",
    }
}

pub(crate) fn protocol_short_name(protocol: &ProxyProtocol) -> &'static str {
    sockrocket_gui::node_list::protocol_short_name(protocol)
}

pub(crate) fn node_transport_summary(node: &Node) -> String {
    match node.protocol {
        ProxyProtocol::Wireguard { .. } => "WireGuard / UDP".into(),
        ProxyProtocol::AnyTls { .. } if node.transport.is_none() => "TLS".into(),
        _ => transport_summary(node.transport.as_ref()),
    }
}

pub(crate) fn transport_summary(transport: Option<&TransportConfig>) -> String {
    match transport {
        None => "TCP".to_string(),
        Some(transport) => {
            let mode = match transport.transport_type {
                TransportType::Tcp => "TCP",
                TransportType::Tls => "TLS",
                TransportType::WebSocket => "WebSocket",
                TransportType::Xhttp => "XHTTP",
                TransportType::Quic => "QUIC",
                TransportType::Grpc => "gRPC",
                TransportType::HttpUpgrade => "httpupgrade",
                TransportType::Reality => "Reality",
            };

            let mut parts = vec![mode.to_string()];
            if let Some(tls) = &transport.tls
                && let Some(sni) = &tls.sni
            {
                parts.push(format!("SNI {sni}"));
            }
            if let Some(ws) = &transport.ws
                && let Some(path) = &ws.path
                && !path.is_empty()
            {
                parts.push(format!("Path {}", path));
            }
            if let Some(reality) = &transport.reality
                && let Some(sni) = &reality.sni
            {
                parts.push(format!("Server {}", sni));
            }
            parts.join(" · ")
        }
    }
}

pub(crate) fn security_summary(node: &Node) -> String {
    if let Some(transport) = &node.transport {
        if let Some(tls) = &transport.tls {
            return if tls.skip_cert_verify {
                "TLS (skip cert verify)".to_string()
            } else {
                "TLS".to_string()
            };
        }
        if transport.reality.is_some() {
            return "Reality".to_string();
        }
    }

    match node.protocol {
        ProxyProtocol::Tuic { .. } | ProxyProtocol::Hysteria2 { .. } => "QUIC + TLS".to_string(),
        ProxyProtocol::AnyTls { .. } => "TLS".to_string(),
        ProxyProtocol::Wireguard { .. } => "WireGuard encryption".to_string(),
        _ => "Default".to_string(),
    }
}

pub(crate) fn auth_summary(protocol: &ProxyProtocol) -> String {
    match protocol {
        ProxyProtocol::Shadowsocks { cipher, .. } => format!("Cipher {cipher}"),
        ProxyProtocol::VMess {
            cipher, alter_id, ..
        } => {
            format!("Cipher {cipher}, alterId {alter_id}")
        }
        ProxyProtocol::VLess { flow, .. } => flow
            .as_ref()
            .map(|flow| format!("Flow {flow}"))
            .unwrap_or_else(|| "UUID auth".to_string()),
        ProxyProtocol::Tuic {
            congestion_control, ..
        } => format!("Congestion {congestion_control}"),
        ProxyProtocol::Trojan { .. } => "Password auth".to_string(),
        ProxyProtocol::Hysteria2 { .. } => "Password auth".to_string(),
        ProxyProtocol::Mieru { .. } => "Username and password".into(),
        ProxyProtocol::AnyTls { .. } => "Password auth".to_string(),
        ProxyProtocol::Wireguard { .. } => "WireGuard key pair".to_string(),
    }
}

fn ensure_network_guardian() -> anyhow::Result<()> {
    sockrocket_core::network_guardian::ensure(
        proxy_journal_path().ok_or_else(|| anyhow::anyhow!("No config directory"))?,
        route_journal_path().ok_or_else(|| anyhow::anyhow!("No config directory"))?,
    )
}
