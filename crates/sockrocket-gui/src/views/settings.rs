//! Desktop preferences and shared overview controls.
use crate::app::*;
use crate::theme::*;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::Sizable as _;
use gpui_component::input::InputState;
use gpui_component::{Icon, Size as ComponentSize};
use sockrocket_gui::i18n::{self, t};

/// Map a legacy status-message prefix to an [`AlertKind`] (mirrors the
/// `status_text_color` mapping in app.rs).
fn alert_kind_for(message: &str) -> AlertKind {
    if message.starts_with('✓') || message.starts_with('✅') {
        AlertKind::Success
    } else if message.starts_with('✗') || message.starts_with('❌') {
        AlertKind::Danger
    } else if message.starts_with('⚠') {
        AlertKind::Warning
    } else {
        AlertKind::Info
    }
}

/// 1px BORDER() hairline separating zones inside a card.
fn hairline() -> Div {
    div()
        .h(px(1.0))
        .w_full()
        .flex_shrink_0()
        .bg(rgba(with_alpha(BORDER(), 0x99)))
}

fn dns_button(id: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    primary_button(id, label)
        .bg(rgba(with_alpha(ACCENT(), 0x15)))
        .text_color(rgb(ACCENT()))
}

/// Keep the toggle at the edge even when permission errors wrap.
fn preference_row(
    title: &'static str,
    description: impl Into<SharedString>,
    control: impl IntoElement,
) -> Div {
    div()
        .w_full()
        .py_1()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_size(px(BODY))
                        .text_color(rgb(TEXT_PRIMARY()))
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(SMALL))
                        .text_color(rgb(TEXT_SECONDARY()))
                        .child(description.into()),
                ),
        )
        .child(control)
}

fn tun_requirements() -> &'static str {
    t(match std::env::consts::OS {
        "macos" => "settings.tun.mac",
        "windows" => "settings.tun.windows",
        "linux" => "settings.tun.linux",
        _ => "settings.tun.unsupported",
    })
}

impl AppState {
    /// The toggle is the user's preference. The second line describes the
    /// observed OS setting, which might belong to another application.
    pub(super) fn system_proxy_row(&self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let state = self.system_proxy_status.as_str();
        let status = if self.system_proxy_pending {
            t("settings.os_proxy_pending").to_owned()
        } else if state.starts_with("Error:") {
            state
                .split(" (bypass:")
                .next()
                .unwrap_or_default()
                .to_owned()
        } else if self.system_proxy_enabled {
            let owner = if self.system_proxy_managed_by_app {
                t("settings.os_proxy_owned")
            } else {
                t("settings.os_proxy_external")
            };
            let endpoint = state.strip_prefix("Enabled: ").unwrap_or(state);
            let endpoint = endpoint.split(" (bypass:").next().unwrap_or_default();
            format!("{owner} · {endpoint}")
        } else if state == "Disabled" {
            t("settings.os_proxy_off").to_string()
        } else {
            state.to_string()
        };
        let detail = self.system_proxy_status.clone();
        preference_row(
            t("settings.auto_proxy"),
            format!("{}\n{status}", t("settings.auto_proxy_hint")),
            toggle_switch(id, self.auto_system_proxy)
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_auto_system_proxy(!this.auto_system_proxy, cx);
                })),
        )
    }

    pub(super) fn tun_row(&self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let pending = self.tun_mode_on() && !self.tun_enabled && !self.tun_starting;
        let caption = match self.tun_status.as_str() {
            _ if self.elevation_pending => t("settings.tun.approval"),
            _ if pending => t("settings.tun.pending"),
            "Disabled" | "" => tun_requirements(),
            "Starting TUN..." | "Preparing TUN driver..." => t("settings.tun.starting"),
            "Checking WinTun driver..." => t("settings.tun.driver"),
            "Stopping TUN..." => t("settings.tun.stopping"),
            status if self.tun_enabled && status.starts_with('✅') => t("settings.tun.active"),
            status => status,
        };
        let switch = toggle_switch(id, self.tun_mode_on());
        let switch = if sockrocket_core::tun_supported() && !self.elevation_pending {
            switch.on_click(cx.listener(|this, _, _, cx| this.toggle_tun(cx)))
        } else {
            switch.opacity(0.45).cursor_default()
        };
        preference_row(t("settings.tun"), caption.to_owned(), switch)
    }

    fn language_row(&self, cx: &mut Context<Self>) -> Div {
        let controls = i18n::Locale::available().iter().map(|&locale| {
            seg_button(
                SharedString::from(format!("language-{}", locale.id())),
                locale.display_name(),
                i18n::current_locale() == locale,
            )
            .on_click(
                cx.listener(move |this, _, window, cx| this.change_language(locale, window, cx)),
            )
        });
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .py_1()
            .child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_SECONDARY()))
                    .child(t("settings.language")),
            )
            .child(seg_group().children(controls))
    }

    fn dns_card(&self, cx: &mut Context<Self>) -> Div {
        use sockrocket_core::config::dns::AddressStrategy::*;
        let strategies = [
            (PreferIpv4, "settings.dns.prefer4"),
            (PreferIpv6, "settings.dns.prefer6"),
            (Ipv4Only, "settings.dns.only4"),
            (Ipv6Only, "settings.dns.only6"),
        ]
        .into_iter()
        .map(|(strategy, key)| {
            seg_button(key, t(key), self.dns_draft.strategy == strategy).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.dns_draft.strategy = strategy;
                    cx.notify();
                },
            ))
        });
        card()
            .child(section_label("DNS"))
            .child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_SECONDARY()))
                    .child(t("settings.dns.hint")),
            )
            .child(div().text_size(px(SMALL)).child(t("settings.dns.direct")))
            .child(gpui_component::input::Input::new(&self.dns_direct_input).xsmall())
            .child(div().text_size(px(SMALL)).child(t("settings.dns.proxy")))
            .child(gpui_component::input::Input::new(&self.dns_proxy_input).xsmall())
            .child(
                div()
                    .text_size(px(SMALL))
                    .child(t("settings.dns.bootstrap")),
            )
            .child(gpui_component::input::Input::new(&self.dns_bootstrap_input).xsmall())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(seg_group().flex_wrap().children(strategies))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_size(px(SMALL)).child(t("settings.dns.cache")))
                            .child(
                                toggle_switch("dns-cache", self.dns_draft.cache_enabled).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.dns_draft.cache_enabled =
                                            !this.dns_draft.cache_enabled;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        primary_button("dns-save", t("settings.dns.save"))
                            .on_click(cx.listener(|this, _, _, cx| this.apply_dns_settings(cx))),
                    )
                    .child(dns_button("dns-reload", t("settings.dns.reload")).on_click(
                        cx.listener(|this, _, window, cx| this.reload_dns_form(window, cx)),
                    )),
            )
            .child(
                div()
                    .text_size(px(MICRO))
                    .text_color(rgb(TEXT_MUTED()))
                    .child(t("settings.dns.policy")),
            )
    }

    pub(crate) fn set_theme(&mut self, theme: AppTheme, cx: &mut Context<Self>) {
        if current_theme() == theme {
            return;
        }
        apply_theme(theme, cx);
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn render_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let listen_addr_input = self.listen_addr_input.clone();
        let socks_port_input = self.socks_port_input.clone();
        let http_port_input = self.http_port_input.clone();
        let settings_status = self.settings_status.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.page_header_v3(
                "icons/nav-settings.svg",
                ACCENT(),
                t("settings.title"),
                t("settings.section.system"),
            ))
            // === PROXY card (v2: three label/input rows + Apply Changes) ===
            .child(
                card()
                    .child(section_label(t("settings.section.proxy")))
                    .child(self.setting_row(t("settings.listen_address"), &listen_addr_input))
                    .child(self.setting_row(t("settings.socks_port"), &socks_port_input))
                    .child(self.setting_row(t("settings.http_port"), &http_port_input))
                    .child(alert_strip(
                        AlertKind::Warning,
                        t("settings.listeners_restart_hint"),
                    ))
                    .child(hairline())
                    .child(
                        primary_button("apply-settings", t("settings.apply")).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.apply_settings(cx);
                            }),
                        ),
                    )
                    .when(!settings_status.is_empty(), |d| {
                        d.child(alert_strip(
                            alert_kind_for(&settings_status),
                            settings_status,
                        ))
                    }),
            )
            .child(self.dns_card(cx))
            .child(
                card()
                    .child(section_label(t("settings.section.system")))
                    .child(self.system_proxy_row("system-proxy-toggle", cx))
                    .child(hairline())
                    .child(self.tun_row("tun-mode-toggle", cx))
                    .child(hairline())
                    .child(preference_row(
                        t("settings.resume"),
                        t("settings.resume_hint"),
                        toggle_switch("resume-on-launch", self.resume_on_launch).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.set_resume_on_launch(!this.resume_on_launch, cx)
                            }),
                        ),
                    ))
                    .child(hairline())
                    .child(self.language_row(cx))
                    .child(hairline())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .py(px(4.0))
                            .child(
                                div()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_SECONDARY()))
                                    .child(t("settings.theme")),
                            )
                            // Interactive Light/Dark picker (v2 theme selector).
                            .child(
                                seg_group()
                                    .child(
                                        seg_button(
                                            "theme-light",
                                            t("settings.theme.light"),
                                            current_theme() == AppTheme::Light,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_theme(AppTheme::Light, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        seg_button(
                                            "theme-dark",
                                            t("settings.theme.dark"),
                                            current_theme() == AppTheme::Dark,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_theme(AppTheme::Dark, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            .child(
                card()
                    .child(section_label(t("settings.network")))
                    .child(
                        div()
                            .text_size(px(SMALL))
                            .text_color(rgb(TEXT_SECONDARY()))
                            .child("HTTP/HTTPS · SOCKS5 TCP and UDP · TUN TCP and UDP"),
                    )
                    .child(
                        div()
                            .text_size(px(MICRO))
                            .text_color(rgb(TEXT_MUTED()))
                            .child(t("settings.network.details")),
                    ),
            )
            // === ABOUT card (v2: gradient logo + name/version + GitHub) ===
            .child(
                card()
                    .child(section_label(t("settings.section.about")))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(40.0))
                                    .h(px(40.0))
                                    .rounded(px(12.0))
                                    .flex_shrink_0()
                                    .bg(rgb(ACCENT()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::empty()
                                            .path("icons/sockrocket.svg")
                                            .with_size(ComponentSize::Size(px(20.0)))
                                            .text_color(rgb(0xffffff)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(BODY))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(TEXT_PRIMARY()))
                                            .child(t("settings.about.name")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(MICRO))
                                            .text_color(rgb(TEXT_MUTED()))
                                            .child(format!(
                                                "v{} · Rust + GPUI",
                                                env!("CARGO_PKG_VERSION")
                                            )),
                                    ),
                            ),
                    )
                    .child(hairline())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .id("about-github")
                                    .flex()
                                    .flex_row()
                                    .px_3()
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_SECONDARY()))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(BG_HOVER())))
                                    .child(t("settings.about.github"))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.open_url("https://github.com/sockrockets/sockrocket");
                                    })),
                            )
                            .child(
                                div()
                                    .id("about-check-update")
                                    .flex()
                                    .flex_row()
                                    .px_3()
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_SECONDARY()))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(BG_HOVER())))
                                    .child(t("settings.about.check_update"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.check_for_updates(cx);
                                    })),
                            )
                            .children(self.update_download_url.as_ref().map(|_| {
                                div()
                                    .id("about-open-download")
                                    .flex()
                                    .flex_row()
                                    .px_3()
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .bg(rgba(with_alpha(ACCENT(), 0x22)))
                                    .border_1()
                                    .border_color(rgba(with_alpha(ACCENT(), 0x66)))
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_ACCENT()))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgba(with_alpha(ACCENT(), 0x33))))
                                    .child(t("settings.about.open_download"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_update_download(cx);
                                    }))
                            })),
                    )
                    .children(if !self.settings_status.is_empty() {
                        Some(
                            div()
                                .mt_2()
                                .text_size(px(TINY))
                                .text_color(rgb(TEXT_MUTED()))
                                .child(self.settings_status.clone()),
                        )
                    } else {
                        None
                    })
                    .children(self.update_download_url.as_ref().map(|_| {
                        div()
                            .mt_1()
                            .text_size(px(TINY))
                            .text_color(rgb(TEXT_MUTED()))
                            .child(t("settings.about.update_keep_config"))
                    })),
            )
    }

    /// v2 setting row: SMALL TEXT_SECONDARY() label on the left, input in a
    /// 160px (w-40) BG_HOVER() + BORDER() rounded-lg well on the right.
    pub(crate) fn setting_row(&self, label: &str, input: &Entity<InputState>) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_SECONDARY()))
                    .child(label.to_string()),
            )
            .child(
                div()
                    .w(px(160.0))
                    .flex_shrink_0()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                    .bg(rgb(BG_HOVER()))
                    .px_2()
                    .child(gpui_component::input::Input::new(input).xsmall()),
            )
    }
}
