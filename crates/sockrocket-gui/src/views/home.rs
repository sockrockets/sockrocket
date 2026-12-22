// === Home View (macOS-leaning) ===
// One composition: connection hero + preference rows + optional alerts.
// Stats sit inline in the hero; no dashboard card grid.

use crate::app::*;
use crate::theme::*;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sockrocket_core::ProxyMode;
use sockrocket_gui::i18n::t;

impl AppState {
    pub(crate) fn render_home(&mut self, cx: &mut Context<Self>) -> Div {
        // Bandwidth sampling happens in the 1s UI heartbeat (see
        // AppState::sample_bandwidth) so the status bar stays live on every
        // page; here we only read the latest values.
        let upload_speed = self.upload_speed_bps;
        let download_speed = self.download_speed_bps;

        let kind = self.connection_status_kind();
        let direct = self.proxy_running && self.proxy_mode == ProxyMode::Direct;

        // Current node: the active connection first, the pending selection
        // otherwise (mirrors what the Connect button would use).
        let display_node = self
            .active_proxy_node
            .or(self.selected_node)
            .and_then(|i| self.nodes.get(i));

        // Import lives on the Subscriptions page. Keep Disconnect available
        // if a live catalog refresh removes the last node.
        if !self.proxy_running && self.nodes.is_empty() {
            return div().child(empty_state(
                t("home.empty"),
                Some(
                    Button::new("home-import")
                        .xsmall()
                        .primary()
                        .label(t("home.import"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_view(ActiveView::Config, cx);
                        }))
                        .into_any_element(),
                ),
            ));
        }

        // --- Recent events / warnings (v2 tinted rows) ---
        let mut events: Vec<(AlertKind, SharedString)> = Vec::new();
        match kind {
            // Unreachable: Danger row carrying the real failure reason.
            StatusKind::Unreachable => {
                events.push((
                    AlertKind::Danger,
                    self.proxy_validation_status.clone().into(),
                ));
            }
            // Hard errors (start failure, crash, task error).
            StatusKind::Error => {
                events.push((AlertKind::Danger, self.proxy_status.clone().into()));
            }
            _ => {}
        }
        // Health-monitor failover is informational.
        if self.health_status.starts_with("✓ Auto-switched") {
            events.push((AlertKind::Info, self.health_status.clone().into()));
        }
        if self.health_status.starts_with(['⚠', '✗']) {
            events.push((AlertKind::Warning, self.health_status.clone().into()));
        }

        // --- Stat-card inputs (live via the 1s UI heartbeat) ---
        let active_conns = self
            .proxy_stats
            .as_ref()
            .map(|s| s.active_connections())
            .unwrap_or(0);
        let session_bytes = self
            .proxy_stats
            .as_ref()
            .map(|s| s.bytes_sent().saturating_add(s.bytes_received()))
            .unwrap_or(0);
        let node_latency = display_node.filter(|_| !direct).and_then(|n| n.latency_ms);
        let up_hist: Vec<f64> = self.upload_history.iter().cloned().collect();
        let down_hist: Vec<f64> = self.download_history.iter().cloned().collect();

        // --- Hero state (same labels as status bar / chrome) ---
        let hero_status = kind.label();
        let (up_val, up_unit) = speed_parts(upload_speed);
        let (down_val, down_unit) = speed_parts(download_speed);

        let connect_btn = {
            let btn = div()
                .id("connect-btn")
                .flex_shrink_0()
                .px_5()
                .py(px(7.0))
                .rounded(px(8.0))
                .text_size(px(BODY))
                .font_weight(FontWeight::SEMIBOLD);
            if kind == StatusKind::Disconnecting {
                btn.text_color(rgb(TEXT_MUTED())).child(kind.label())
            } else if self.proxy_running {
                btn.bg(rgba(with_alpha(DANGER(), 0x28)))
                    .text_color(rgb(DANGER()))
                    .child(t(if self.proxy_verifying {
                        "home.cancel"
                    } else {
                        "home.disconnect"
                    }))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_proxy(cx)))
            } else {
                let needs_selection = display_node.is_none();
                btn.bg(rgb(ACCENT()))
                    .text_color(rgb(0xffffff))
                    .child(t(if needs_selection {
                        "home.choose"
                    } else {
                        "home.connect"
                    }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if needs_selection {
                            this.set_view(ActiveView::Nodes, cx);
                        } else {
                            this.toggle_proxy(cx);
                        }
                    }))
            }
        };

        let node_caption = if direct {
            t("status.direct").to_owned()
        } else {
            display_node
                .map(|node| {
                    format!(
                        "{} · {} · {}",
                        node.name,
                        protocol_short_name(&node.protocol),
                        node.port
                    )
                })
                .unwrap_or_else(|| t("home.select_node").to_owned())
        };

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.page_header_v3(
                "icons/nav-dashboard.svg",
                ACCENT(),
                t("nav.dashboard"),
                t("home.subtitle"),
            ))
            // === Hero: status + CTA + speeds/metrics (one surface) ===
            .child(
                card()
                    .p(px(24.0))
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_4()
                            .child(status_dot(kind.color()))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(HEADING))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY()))
                                            .child(hero_status),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(SMALL))
                                            .text_color(rgb(TEXT_SECONDARY()))
                                            .truncate()
                                            .child(node_caption),
                                    ),
                            )
                            .when(kind == StatusKind::Unreachable, |d| {
                                d.child(
                                    tint_action("home-retry", t("home.retry"))
                                        .flex_shrink_0()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.retry_validation(cx)),
                                        ),
                                )
                            })
                            .child(connect_btn),
                    )
                    .child(hairline())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_end()
                            .flex_wrap()
                            .gap(px(14.0))
                            .child(speed_block("↑", &up_val, &up_unit, TEXT_PRIMARY()))
                            .child(speed_block("↓", &down_val, &down_unit, TEXT_PRIMARY()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .max_w(px(240.0))
                                    .child(throughput_sparkline(&up_hist, &down_hist, 28.0)),
                            )
                            .child(
                                inline_metric(
                                    t("nav.connections"),
                                    format!("{active_conns}"),
                                    TEXT_PRIMARY(),
                                )
                                .ml_auto(),
                            )
                            .child(inline_metric(
                                t("home.traffic"),
                                format_bytes(session_bytes),
                                TEXT_PRIMARY(),
                            ))
                            .child(inline_metric(
                                t("home.latency"),
                                node_latency
                                    .map(|ms| format!("{ms} ms"))
                                    .unwrap_or_else(|| "—".into()),
                                node_latency
                                    .map(|ms| latency_color(ms as u64))
                                    .unwrap_or(TEXT_MUTED()),
                            )),
                    ),
            )
            // === Preferences group (Settings-style rows) ===
            .child(
                card()
                    .p(px(0.0))
                    .gap_0()
                    .child(
                        div()
                            .px_4()
                            .py_2()
                            .child(self.system_proxy_row("home-sysproxy", cx)),
                    )
                    .child(div().px_4().child(hairline()))
                    .child(div().px_4().py_2().child(self.tun_row("home-tun", cx)))
                    .child(div().px_4().child(hairline()))
                    .child(
                        div()
                            .id("home-rules-row")
                            .w_full()
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(BG_HOVER())))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_view(ActiveView::Rules, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(BODY))
                                            .text_color(rgb(TEXT_PRIMARY()))
                                            .child(t("nav.rules")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(SMALL))
                                            .text_color(rgb(TEXT_SECONDARY()))
                                            .child(if self.proxy_mode != ProxyMode::Rule {
                                                t("home.rules_inactive").to_owned()
                                            } else if self.rules.is_empty() {
                                                t("home.rules_default").to_owned()
                                            } else {
                                                format!("{} {}", self.rules.len(), t("rules.count"))
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(ACCENT()))
                                    .child(t("home.open")),
                            ),
                    ),
            )
            .when(!events.is_empty(), |d| {
                d.child(
                    card().child(section_label(t("home.attention"))).children(
                        events
                            .iter()
                            .map(|(kind, msg)| alert_strip(*kind, msg.clone())),
                    ),
                )
            })
    }
}

/// Split "1.2 MB/s" into ("1.2", "MB/s") for the v2 value+unit readout.
fn speed_parts(bps: f64) -> (String, String) {
    let s = format_speed(bps);
    match s.split_once(' ') {
        Some((v, u)) => (v.to_string(), u.to_string()),
        None => (s, String::new()),
    }
}

/// Compact speed readout for the hero footer.
fn speed_block(arrow: &str, value: &str, unit: &str, color: u32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_baseline()
        .gap_1()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(SMALL))
                .text_color(rgb(TEXT_SECONDARY()))
                .child(arrow.to_string()),
        )
        .child(
            div()
                .text_size(px(BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(color))
                .child(value.to_string()),
        )
        .child(
            div()
                .text_size(px(TINY))
                .text_color(rgb(TEXT_MUTED()))
                .child(unit.to_string()),
        )
}

/// 1px hairline divider between in-card sections (no nested cards, §3).
fn hairline() -> Div {
    div()
        .h(px(1.0))
        .w_full()
        .flex_shrink_0()
        .bg(rgba(with_alpha(BORDER(), 0x99)))
}
