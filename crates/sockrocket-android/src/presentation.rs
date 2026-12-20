use crate::runtime::{ConnState, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Primary {
    Import,
    Select,
    Connect,
    Direct,
    Retry,
    Cancel,
    Disconnect,
    Wait,
}

impl Primary {
    pub fn for_snapshot(s: &Snapshot) -> Self {
        match s.state {
            ConnState::Connected => Self::Disconnect,
            ConnState::Connecting => Self::Cancel,
            ConnState::Disconnecting => Self::Wait,
            _ if s.busy => Self::Wait,
            _ if s.mode == sockrocket_core::ProxyMode::Direct => Self::Direct,
            _ if s.nodes.is_empty() => Self::Import,
            _ if s.selected.is_none() => Self::Select,
            ConnState::Error => Self::Retry,
            _ => Self::Connect,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Import => "导入节点",
            Self::Select => "选择节点",
            Self::Connect => "连接 VPN",
            Self::Direct => "启动直连 VPN",
            Self::Retry => "重新连接",
            Self::Cancel => "取消连接",
            Self::Disconnect => "断开连接",
            Self::Wait => "请稍候…",
        }
    }
}

pub(crate) fn bytes(value: u64) -> String {
    if value < 1024 {
        return format!("{value} B");
    }
    let mut v = value as f64;
    for unit in ["KB", "MB", "GB", "TB"] {
        v /= 1024.;
        if v < 1024. || unit == "TB" {
            return format!("{v:.1} {unit}");
        }
    }
    unreachable!()
}
pub(crate) fn rate(value: u64) -> String {
    format!("{}/s", bytes(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;
    use sockrocket_core::AppConfig;

    #[test]
    fn guides_first_launch_and_keeps_disconnect_available_during_edits() {
        let mut config = AppConfig::default();
        assert_eq!(
            Primary::for_snapshot(&Snapshot::new(&config)),
            Primary::Import
        );
        catalog::import_text(&mut config, "trojan://fixture@one.invalid:443#One").unwrap();
        let mut view = Snapshot::new(&config);
        assert_eq!(Primary::for_snapshot(&view), Primary::Connect);
        assert_eq!(Primary::for_snapshot(&view).label(), "连接 VPN");
        view.selected = None;
        assert_eq!(Primary::for_snapshot(&view), Primary::Select);
        view.selected = Some(0);
        view.state = ConnState::Error;
        assert_eq!(Primary::for_snapshot(&view), Primary::Retry);
        view.busy = true;
        assert_eq!(Primary::for_snapshot(&view), Primary::Wait);
        view.state = ConnState::Connecting;
        assert_eq!(Primary::for_snapshot(&view), Primary::Cancel);
        view.state = ConnState::Connected;
        assert_eq!(Primary::for_snapshot(&view), Primary::Disconnect);
        view.state = ConnState::Disconnecting;
        assert_eq!(Primary::for_snapshot(&view), Primary::Wait);
    }

    #[test]
    fn direct_mode_is_explicit_even_without_a_node() {
        let mut view = Snapshot::new(&AppConfig::default());
        view.mode = sockrocket_core::ProxyMode::Direct;
        assert_eq!(Primary::for_snapshot(&view), Primary::Direct);
        assert!(Primary::for_snapshot(&view).label().contains("直连"));
        view.state = ConnState::Connected;
        assert_eq!(Primary::for_snapshot(&view), Primary::Disconnect);
    }

    #[test]
    fn traffic_labels_use_rates_only_for_throughput() {
        assert_eq!(rate(0), "0 B/s");
        assert_eq!(rate(1536), "1.5 KB/s");
        assert_eq!(bytes(4 * 1024 * 1024 * 1024), "4.0 GB");
    }
}
