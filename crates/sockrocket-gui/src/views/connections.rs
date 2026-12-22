//! The core records listener protocol, destination, time, traffic and lifecycle.
//! The current exit and routing mode cannot identify a previous connection.

use crate::app::*;
use crate::theme::*;
use gpui::*;
use sockrocket_gui::i18n::t;

impl AppState {
    pub(crate) fn render_connections(&mut self, cx: &mut Context<Self>) -> Div {
        let filter = self.conn_filter;
        let (rows, active, total) = match self.proxy_stats.as_ref() {
            Some(stats) => (
                stats.recent_connections(60, |record| {
                    filter.matches(record.proto) && (filter != ConnFilter::Active || record.active)
                }),
                stats.active_connections(),
                stats.total_connections(),
            ),
            None => (Vec::new(), 0, 0),
        };
        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap_3()
            .child(self.page_header_v3(
                "icons/nav-connections.svg",
                ACCENT(),
                t("nav.connections"),
                t("connections.recent"),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_1()
                    .child(mini_badge(
                        format!("{} {active}", t("connections.active")),
                        ACCENT(),
                    ))
                    .child(
                        div()
                            .text_size(px(MICRO))
                            .text_color(rgb(TEXT_MUTED()))
                            .child(format!("{} {total}", t("connections.total"))),
                    ),
            );

        let mut chips = seg_group().mb_2();
        for f in [
            ConnFilter::All,
            ConnFilter::Active,
            ConnFilter::Socks5,
            ConnFilter::Http,
            ConnFilter::Tun,
        ] {
            let label = match f {
                ConnFilter::All => t("nodes.all"),
                ConnFilter::Active => t("connections.active"),
                _ => f.label(),
            };
            chips = chips.child(
                seg_button(
                    SharedString::from(format!("conn-filter-{}", f.label())),
                    label,
                    f == filter,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.conn_filter = f;
                    cx.notify();
                })),
            );
        }

        let table_head = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(8.0))
            .border_b_1()
            .border_color(rgba(with_alpha(BORDER(), 0x99)))
            .child(head_col(t("nodes.protocol"), 60.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(head_text(t("connections.destination"))),
            )
            .child(head_col(t("connections.started"), 62.0))
            .child(head_col(t("connections.sent"), 72.0))
            .child(head_col(t("connections.received"), 72.0))
            .child(head_col(t("connections.state"), 80.0));

        let mut body = div().flex().flex_col();
        if rows.is_empty() {
            let hint = if !self.proxy_running {
                t("connections.off")
            } else if filter == ConnFilter::All {
                t("connections.waiting")
            } else {
                t("connections.empty")
            };
            let action = if !self.proxy_running {
                Some(
                    tint_action("connections-overview", t("nav.dashboard"))
                        .on_click(cx.listener(|this, _, _, cx| this.set_view(ActiveView::Home, cx)))
                        .into_any_element(),
                )
            } else if filter != ConnFilter::All {
                Some(
                    tint_action("connections-reset", t("nodes.reset"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.conn_filter = ConnFilter::All;
                            cx.notify();
                        }))
                        .into_any_element(),
                )
            } else {
                None
            };
            body = body.child(empty_state(hint, action));
        } else {
            // Show new connections first so they are visible without scrolling.
            for (index, record) in rows.into_iter().enumerate() {
                let (label, color) = if record.active {
                    (t("connections.active"), SUCCESS())
                } else if record.completion == Some("interrupted") {
                    (t("connections.interrupted"), WARNING())
                } else {
                    (t("connections.closed"), TEXT_MUTED())
                };
                let started = i64::try_from(record.started_unix)
                    .ok()
                    .and_then(|time| chrono::DateTime::from_timestamp(time, 0))
                    .map(|time| {
                        time.with_timezone(&chrono::Local)
                            .format("%H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_else(|| "—".to_string());
                let dest = record.dest;
                let row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgba(with_alpha(BORDER(), 0x66)))
                    .hover(|s| s.bg(rgb(BG_HOVER())))
                    .child(data_col(record.proto.to_string(), 60.0))
                    .child(
                        div()
                            .id(("conn-destination", index))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(SMALL))
                            .text_color(rgb(TEXT_PRIMARY()))
                            .child(dest.clone())
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(dest.clone())
                                    .build(window, cx)
                            }),
                    )
                    .child(data_col(started, 62.0))
                    .child(data_col(format_bytes(record.bytes_up), 72.0))
                    .child(data_col(format_bytes(record.bytes_down), 72.0))
                    .child(
                        div()
                            .w(px(80.0))
                            .flex_shrink_0()
                            .flex()
                            .child(mini_badge(label, color)),
                    );
                body = body.child(row);
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_3()
            .h_full()
            .child(header)
            .child(chips)
            .child(
                card()
                    .p_0()
                    .gap_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(table_head)
                    .child(
                        div()
                            .id("conn-table-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(body),
                    ),
            )
    }
}

fn head_text(label: &'static str) -> Div {
    div()
        .text_size(px(MICRO))
        .text_color(rgb(TEXT_MUTED()))
        .child(label)
}

fn head_col(label: &'static str, w: f32) -> Div {
    div().w(px(w)).flex_shrink_0().child(head_text(label))
}

fn data_col(text: String, w: f32) -> Div {
    div()
        .w(px(w))
        .flex_shrink_0()
        .truncate()
        .text_size(px(MICRO))
        .font_family(MONO_FONT)
        .text_color(rgb(TEXT_MUTED()))
        .child(text)
}
