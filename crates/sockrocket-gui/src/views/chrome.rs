// === Chrome (macOS-leaning): title bar, labeled sidebar, status bar ===
// Title bar holds the brand, drag strip, mode segmented control and node.
// Sidebar shows localized names and native shortcuts.
// StatusBar 28px: quiet meta, hairline top.

use crate::app::*;
use crate::theme::*;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::{Icon, Sizable as _, Size, TitleBar};
use sockrocket_core::ProxyMode;

use gpui_component::InteractiveElementExt as _;
use sockrocket_gui::i18n::{self, t};

/// Only bindings actually registered with Cmd in main.rs use this formatter.
pub(super) fn shortcut_label(shortcut: &str) -> String {
    if cfg!(target_os = "macos") {
        shortcut.replace("Ctrl+Shift+", "⇧⌘").replace("Ctrl+", "⌘")
    } else {
        shortcut.to_string()
    }
}

/// 1px vertical separator used between status bar items.
fn vsep() -> Div {
    div()
        .w(px(1.0))
        .h(px(10.0))
        .flex_shrink_0()
        .bg(rgba(with_alpha(BORDER(), 0x99)))
}

/// Quiet status bar meta item.
fn statusbar_item(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(MICRO))
        .text_color(rgb(TEXT_SECONDARY()))
        .child(text.into())
}

/// Never advertise a configured wildcard as an endpoint. Only a listener
/// that actually bound its socket can be copied into another application.
fn listener_item(
    label: &'static str,
    scheme: &'static str,
    configured: u16,
    active: Option<std::net::SocketAddr>,
) -> Stateful<Div> {
    let port = active.map_or(configured, |address| address.port());
    statusbar_item(format!("{label} {port}"))
        .id(scheme)
        .when_some(active, |d, address| {
            let url = format!("{scheme}://{address}");
            let tip = format!("{} · {url}", t("chrome.copy_listener"));
            d.cursor_pointer()
                .hover(|s| s.text_color(rgb(TEXT_ACCENT())))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                })
        })
}

/// Nav entries of the v2 icon sidebar: (label, shortcut, icon svg path, view).
/// Icon artwork is the heroicon set from ui-prototype-v2.
/// Shortcut labels must match the key bindings in main.rs.
pub(super) const NAV_ITEMS: &[(&str, &str, &str, ActiveView)] = &[
    (
        "nav.dashboard",
        "Ctrl+1",
        "icons/nav-dashboard.svg",
        ActiveView::Home,
    ),
    (
        "nav.nodes",
        "Ctrl+2",
        "icons/nav-nodes.svg",
        ActiveView::Nodes,
    ),
    (
        "nav.subscriptions",
        "Ctrl+8",
        "icons/globe.svg",
        ActiveView::Config,
    ),
    (
        "nav.groups",
        "Ctrl+7",
        "icons/nav-groups.svg",
        ActiveView::Groups,
    ),
    (
        "nav.connections",
        "Ctrl+3",
        "icons/nav-connections.svg",
        ActiveView::Connections,
    ),
    (
        "nav.rules",
        "Ctrl+4",
        "icons/nav-rules.svg",
        ActiveView::Rules,
    ),
    ("nav.logs", "Ctrl+5", "icons/nav-logs.svg", ActiveView::Logs),
    (
        "nav.settings",
        "Ctrl+6",
        "icons/nav-settings.svg",
        ActiveView::Settings,
    ),
];

/// 16px nav icon from an embedded SVG asset path.
fn nav_icon(path: &str, color: u32) -> Icon {
    Icon::empty()
        .path(SharedString::from(path.to_string()))
        .with_size(Size::Size(px(16.0)))
        .text_color(rgb(color))
}

/// One caption button (min / max / close). On Windows the area is handed to
/// the OS via `window_control_area` (native snap layout, aero behaviors);
/// elsewhere it falls back to plain click handlers.
#[allow(dead_code)] // used on non-macOS window chrome
fn window_control_button(
    id: &str,
    icon_path: &str,
    area: WindowControlArea,
    is_close: bool,
) -> impl IntoElement {
    let btn = div()
        .id(SharedString::from(id.to_string()))
        .w(px(46.0))
        .h_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(TEXT_SECONDARY()))
        .child(
            Icon::empty()
                .path(SharedString::from(icon_path.to_string()))
                .with_size(Size::Size(px(14.0))),
        );
    let btn = btn.hover(|s| {
        if is_close {
            s.bg(rgba(0xe81123ff)).text_color(rgba(0xffffffff))
        } else {
            s.bg(rgb(BG_HOVER())).text_color(rgb(TEXT_PRIMARY()))
        }
    });
    #[cfg(target_os = "windows")]
    let btn = btn.window_control_area(area);
    #[cfg(not(target_os = "windows"))]
    let btn = btn
        .cursor_pointer()
        .on_click(move |_, window, _| match area {
            WindowControlArea::Min => window.minimize_window(),
            WindowControlArea::Max => window.zoom_window(),
            WindowControlArea::Close => window.remove_window(),
            WindowControlArea::Drag => {}
        });
    btn
}

/// Right-end window controls: minimize / maximize-restore / close.
fn window_control_buttons(window: &mut Window) -> impl IntoElement {
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        div().id("window-controls")
    }
    // X11 and some Wayland compositors draw their own caption controls.
    #[cfg(target_os = "linux")]
    if matches!(window.window_decorations(), Decorations::Server) {
        return div().id("window-controls");
    }
    #[cfg(not(target_os = "macos"))]
    div()
        .id("window-controls")
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .child(window_control_button(
            "win-min",
            "icons/window-minimize.svg",
            WindowControlArea::Min,
            false,
        ))
        .child(if window.is_maximized() {
            window_control_button(
                "win-restore",
                "icons/window-restore.svg",
                WindowControlArea::Max,
                false,
            )
        } else {
            window_control_button(
                "win-max",
                "icons/window-maximize.svg",
                WindowControlArea::Max,
                false,
            )
        })
        .child(window_control_button(
            "win-close",
            "icons/window-close.svg",
            WindowControlArea::Close,
            true,
        ))
}

impl AppState {
    pub fn titlebar_options() -> TitlebarOptions {
        TitlebarOptions {
            title: Some("Sockrocket".into()),
            ..TitleBar::title_bar_options()
        }
    }

    // Binding the listeners is not proof that the selected outbound works.
    // The overview, node badge and footer must always show the same result.
    pub(super) fn connection_status_kind(&self) -> StatusKind {
        if self.proxy_running {
            if self.proxy_verifying {
                if self.live_listeners.is_none() {
                    StatusKind::Connecting
                } else {
                    StatusKind::Verifying
                }
            } else if self.proxy_verified {
                StatusKind::Connected
            } else {
                StatusKind::Unreachable
            }
        } else if self.proxy_stopping {
            StatusKind::Disconnecting
        } else if self.proxy_status.starts_with('✗')
            || self.proxy_status.starts_with("Invalid DNS")
            || self.proxy_status.starts_with("DNS configuration error")
        {
            StatusKind::Error
        } else {
            StatusKind::Stopped
        }
    }

    pub(super) fn change_language(
        &mut self,
        locale: i18n::Locale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if locale == i18n::current_locale() {
            return;
        }
        i18n::set_locale(locale);
        // Update existing input entities without replacing their text or focus.
        for (input, key) in [
            (&self.palette_input, "palette.search"),
            (&self.rule_filter_input, "rules.filter"),
            (&self.rule_group_input, "rules.group.new"),
            (
                &self.rule_pattern_input,
                rule_type_placeholder_key(&self.rule_type_sel, false),
            ),
            (&self.rule_batch_input, "rules.ph.bulk.clash"),
        ] {
            input.update(cx, |state, cx| state.set_placeholder(t(key), window, cx));
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn render_titlebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let direct = self.proxy_running && self.proxy_mode == ProxyMode::Direct;
        let active_node_info = self
            .active_proxy_node
            .or(self.selected_node)
            .and_then(|i| self.nodes.get(i))
            .map(|n| {
                let latency = n
                    .latency_ms
                    .map(|ms| format!("{}ms", ms))
                    .unwrap_or_default();
                if direct {
                    (t("status.direct").to_owned(), String::new())
                } else {
                    (n.name.clone(), latency)
                }
            });

        div()
            .id("title-bar")
            .h(px(52.0))
            .flex_shrink_0()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            // macOS traffic lights sit over the title bar; keep brand clear.
            .pl(if cfg!(target_os = "macos") && !window.is_fullscreen() {
                px(80.0)
            } else {
                px(12.0)
            })
            .bg(rgb(BG_SIDEBAR()))
            .border_b_1()
            .border_color(rgba(with_alpha(BORDER(), 0xcc)))
            // ── Left: quiet brand mark ────────────────────────────────
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .h_full()
                    .child(
                        div()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(6.0))
                            .bg(rgb(ACCENT()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::empty()
                                    .path("icons/sockrocket.svg")
                                    .with_size(Size::Size(px(12.0)))
                                    .text_color(rgb(0xffffff)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(PAGE_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY()))
                            .child(t("chrome.brand")),
                    ),
            )
            // ── Middle: the ONLY window-drag strip. gpui-component's
            // TitleBar marks the whole child area as a Drag region, whose
            // HTCAPTION hit test swallows every click inside it on Windows.
            // Keep interactive elements outside this strip so they stay
            // clickable; only the empty gap drags the window.
            .child(
                div()
                    .id("title-bar-drag")
                    .flex_1()
                    .min_w(px(36.0))
                    .h_full()
                    .window_control_area(WindowControlArea::Drag)
                    .when(cfg!(target_os = "macos"), |d| {
                        d.on_double_click(|_, window, _| window.titlebar_double_click())
                    })
                    .when(cfg!(target_os = "linux"), |d| {
                        // A selection dragged out of an input must not move
                        // the window merely because it crosses this strip.
                        let pending = window.use_state(cx, |_, _| false);
                        let press = pending.clone();
                        let clear = pending.clone();
                        d.on_double_click(|_, window, _| window.zoom_window())
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                press.update(cx, |armed, _| *armed = true);
                            })
                            .on_mouse_down_out(move |_, _, cx| {
                                clear.update(cx, |armed, _| *armed = false);
                            })
                            .on_mouse_down(MouseButton::Right, |event, window, _| {
                                window.show_window_menu(event.position);
                            })
                            .on_mouse_move(move |event, window, cx| {
                                if event.dragging()
                                    && pending.update(cx, |armed, _| std::mem::take(armed))
                                {
                                    window.start_window_move();
                                }
                            })
                    }),
            )
            // ── Right: mode capsule + active node badge ─────────────────
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .h_full()
                    .pr_2()
                    .min_w_0()
                    // Mode: NSSegmentedControl-style
                    .child(
                        seg_group()
                            .flex_shrink_0()
                            .child(
                                seg_button(
                                    "mode-rule",
                                    t("chrome.mode.rule"),
                                    self.proxy_mode == ProxyMode::Rule,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_proxy_mode(ProxyMode::Rule, cx);
                                    },
                                )),
                            )
                            .child(
                                seg_button(
                                    "mode-global",
                                    t("chrome.mode.global"),
                                    self.proxy_mode == ProxyMode::Global,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_proxy_mode(ProxyMode::Global, cx);
                                    },
                                )),
                            )
                            .child(
                                seg_button(
                                    "mode-direct",
                                    t("chrome.mode.direct"),
                                    self.proxy_mode == ProxyMode::Direct,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_proxy_mode(ProxyMode::Direct, cx);
                                    },
                                )),
                            ),
                    )
                    .when(active_node_info.is_some(), |d| d.child(vsep().h(px(14.0))))
                    .children(active_node_info.map(|(name, latency)| {
                        let kind = self.connection_status_kind();
                        div()
                            .id("titlebar-node-badge")
                            .max_w(px(260.0))
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_0p5()
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(BG_HOVER())))
                            .tooltip(|window, cx| {
                                gpui_component::tooltip::Tooltip::new(format!(
                                    "{} · {}",
                                    t("chrome.node_tip"),
                                    shortcut_label("Ctrl+2")
                                ))
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_view(ActiveView::Nodes, cx);
                            }))
                            .child(status_dot(kind.color()))
                            .child(
                                div()
                                    .text_size(px(MICRO))
                                    .text_color(rgb(TEXT_PRIMARY()))
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(name),
                            )
                            .when(!latency.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_size(px(TINY))
                                        .text_color(rgb(TEXT_SECONDARY()))
                                        .child(latency),
                                )
                            })
                    })),
            )
            // ── Window controls (min / max / close) ─────────────────────
            .child(window_control_buttons(window))
    }

    pub(crate) fn render_statusbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.connection_status_kind();

        let (up, down) = if self.proxy_running {
            (
                format_speed(self.upload_speed_bps),
                format_speed(self.download_speed_bps),
            )
        } else {
            ("0 B/s".to_string(), "0 B/s".to_string())
        };

        let node_summary = self
            .active_proxy_node
            .or(self.selected_node)
            .and_then(|i| self.nodes.get(i))
            .map(|n| {
                let latency = n
                    .latency_ms
                    .map(|ms| format!(" · {}ms", ms))
                    .unwrap_or_default();
                if self.proxy_running && self.proxy_mode == ProxyMode::Direct {
                    t("status.direct").to_owned()
                } else {
                    format!("{}{}", n.name, latency)
                }
            })
            .unwrap_or_else(|| t("chrome.no_node").to_string());

        div()
            .w_full()
            .h(px(28.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_4()
            .bg(rgb(BG_SIDEBAR()))
            .border_t_1()
            .border_color(rgba(with_alpha(BORDER(), 0xcc)))
            // ── Left: language · status · node summary ─────────────────
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    // Compact language link (bottom-left; no chip chrome)
                    .child(
                        div()
                            .id("statusbar-language")
                            .flex_shrink_0()
                            .text_size(px(MICRO))
                            .text_color(rgb(TEXT_MUTED()))
                            .cursor_pointer()
                            .hover(|s| s.text_color(rgb(TEXT_SECONDARY())))
                            .tooltip(|window, cx| {
                                gpui_component::tooltip::Tooltip::new(t("settings.language"))
                                    .build(window, cx)
                            })
                            .child(sockrocket_gui::i18n::current_locale().id().to_uppercase())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.change_language(i18n::current_locale().next(), window, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(status_dot(kind.color()))
                            .child(
                                div()
                                    .text_size(px(MICRO))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(TEXT_PRIMARY()))
                                    .child(kind.label()),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(MICRO))
                            .text_color(rgb(TEXT_SECONDARY()))
                            .truncate()
                            .child(node_summary),
                    ),
            )
            // ── Right: ports / throughput / nodes / version ─────────────
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .flex_shrink_0()
                    .child(listener_item(
                        "SOCKS5",
                        "socks5h",
                        self.socks_port,
                        self.live_listeners.map(|ports| ports.socks()),
                    ))
                    .child(listener_item(
                        "HTTP",
                        "http",
                        self.http_port,
                        self.live_listeners.map(|ports| ports.http()),
                    ))
                    .child(statusbar_item(format!("↑ {up}")))
                    .child(statusbar_item(format!("↓ {down}")))
                    .child(statusbar_item(format!(
                        "{} {}",
                        t("nav.nodes"),
                        self.nodes.len()
                    )))
                    .child(statusbar_item(format!("v{}", env!("CARGO_PKG_VERSION")))),
            )
    }

    pub(crate) fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active_view.clone();

        let mut nav = div().flex().flex_col().gap(px(4.0)).px_3().pt_4().flex_1();

        for (i, (key, shortcut, icon, view)) in NAV_ITEMS.iter().enumerate() {
            // Settings sits apart as a secondary group.
            if i == NAV_ITEMS.len() - 1 {
                nav = nav.child(
                    div()
                        .h(px(1.0))
                        .mx_2()
                        .my_2()
                        .bg(rgba(with_alpha(BORDER(), 0xaa))),
                );
            }
            let label = t(key);
            nav =
                nav.child(self.nav_row_item(key, label, shortcut, icon, view.clone(), &active, cx));
        }

        div()
            .w(px(208.0))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_SIDEBAR()))
            .border_r_1()
            .border_color(rgba(with_alpha(BORDER(), 0xcc)))
            .child(
                div()
                    .id("sidebar-search")
                    .mx_3()
                    .mt_4()
                    .px_2()
                    .py_2()
                    .rounded(px(8.0))
                    .bg(rgba(with_alpha(BG_PANEL(), 0x99)))
                    .border_1()
                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .hover(|d| d.bg(rgb(BG_PANEL())))
                    .child(nav_icon("icons/search.svg", TEXT_SECONDARY()))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(SMALL))
                            .text_color(rgb(TEXT_SECONDARY()))
                            .child(t("chrome.search")),
                    )
                    .child(
                        div()
                            .text_size(px(MICRO))
                            .text_color(rgb(TEXT_MUTED()))
                            .child(shortcut_label("Ctrl+K")),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
            )
            .child(nav)
    }

    /// Labeled sidebar row (System Settings style).
    #[allow(clippy::too_many_arguments)]
    fn nav_row_item(
        &self,
        id_key: &str,
        label: &str,
        shortcut: &str,
        icon: &str,
        view: ActiveView,
        active: &ActiveView,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = *active == view;
        let shortcut = shortcut_label(shortcut);
        let tooltip_text = SharedString::from(format!("{} · {}", label, shortcut));

        div()
            .id(SharedString::from(format!("nav-{}", id_key)))
            .w_full()
            .h(px(36.0))
            .px_2()
            .rounded(px(8.0))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .when(is_active, |d| d.bg(rgb(ACCENT())))
            .when(!is_active, |d| d.hover(|s| s.bg(rgb(BG_HOVER()))))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(tooltip_text.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_view(view.clone(), cx);
            }))
            .child(
                div()
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgb(match id_key {
                        "nav.dashboard" => ACCENT(),
                        "nav.nodes" => 0x34a853,
                        "nav.groups" => 0x8856d9,
                        "nav.connections" => 0x00a3a3,
                        "nav.rules" => 0xf09628,
                        "nav.logs" => 0x6e7785,
                        _ => 0x8b8d98,
                    }))
                    .child(nav_icon(icon, 0xffffff)),
            )
            .child(
                div()
                    .text_size(px(BODY))
                    .font_weight(if is_active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(rgb(if is_active { 0xffffff } else { TEXT_PRIMARY() }))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(label.to_string()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(TINY))
                    .text_color(if is_active {
                        rgba(0xffffffcc)
                    } else {
                        rgb(TEXT_MUTED())
                    })
                    .child(shortcut),
            )
    }
}
