// === Nodes View ===

use crate::app::*;
use crate::components::qr::{render_qr, render_qr_fitted};
use crate::theme::*;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};
use gpui_component::{Icon, Size as ComponentSize};
use sockrocket_core::SubscriptionFormat;
use sockrocket_core::config::dedup::subscription_sources;
use sockrocket_core::config::model::{Node, ProxyProtocol};
use sockrocket_core::config::v2ray::node_to_share_uri;
use sockrocket_gui::i18n::t;
use sockrocket_gui::node_actions;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// === Row hover actions (v3) ===
// Row action buttons are revealed with GPUI group_hover styles (pure style
// refinement on hover — no per-hover cx.notify repaint of the whole tree).

/// v3 subscription bar collapse state (starts collapsed like the prototype).
static SUBS_BAR_OPEN: AtomicBool = AtomicBool::new(false);

/// Filter chip: soft fill when active (shared theme recipe).
fn v3_chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    filter_chip(id, label, active)
}

// === Destructive-action two-step confirm (design-system §5.2) ===
// Pure UI state: epoch millis when the action was armed, 0 = disarmed.
// Module-level statics keep this out of the business state in `AppState`.

/// How long a destructive action stays armed before it auto-reverts.
const CONFIRM_WINDOW_MS: u64 = 3_000;

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared with the Config page ("Clear Nodes" two-step confirm).
pub(crate) fn confirm_armed(slot: &AtomicU64) -> bool {
    let armed_at = slot.load(Ordering::Relaxed);
    armed_at != 0 && now_millis().saturating_sub(armed_at) < CONFIRM_WINDOW_MS
}

/// 1px hairline divider (design-system §3: nested sections use a divider, not a card).
fn hairline() -> Div {
    div()
        .w_full()
        .h(px(1.0))
        .bg(rgba(with_alpha(BORDER(), 0x99)))
}

/// Soft action button for toolbar ("Test All" / "Connect").
fn tint_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    tint_action(id, label)
}

/// Sidebar + content horizontal padding (must stay in sync with chrome / content).
const NODES_SIDEBAR_W: f32 = 208.0;
const NODES_CONTENT_PAD_X: f32 = 56.0;

/// How the Nodes page splits list vs detail for the current window width.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NodesLayout {
    /// Side-by-side list + fixed-width detail panel.
    Split { detail_w: u32 },
    /// Stacked: list fills height; detail sits under it when a node is selected.
    Stack,
}

fn nodes_layout(window: &Window) -> NodesLayout {
    let content_w =
        (f32::from(window.viewport_size().width) - NODES_SIDEBAR_W - NODES_CONTENT_PAD_X).max(0.0);
    if content_w >= 780.0 {
        NodesLayout::Split { detail_w: 240 }
    } else if content_w >= 580.0 {
        NodesLayout::Split { detail_w: 200 }
    } else {
        NodesLayout::Stack
    }
}

/// Map a legacy ✓/✗/⚠-prefixed status message to an alert severity so all
/// operation feedback renders through `alert_strip` (design-system §5.3).
fn status_alert_kind(message: &str) -> AlertKind {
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

fn node_checkbox(id: impl Into<ElementId>, checked: bool) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(15.0))
        .h(px(15.0))
        .rounded(px(3.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .border_1()
        .border_color(rgb(if checked { ACCENT() } else { TEXT_MUTED() }))
        .when(checked, |d| {
            d.bg(rgb(ACCENT()))
                .text_size(px(MICRO))
                .text_color(control_mark())
                .child("✓")
        })
}

impl AppState {
    pub(crate) fn shared_nodes(&self) -> Vec<Node> {
        node_actions::shared_nodes(&self.nodes, &self.lan_share_scope)
    }

    fn copy_node_links(&mut self, indices: &[usize], cx: &mut Context<Self>) {
        let mut links = Vec::with_capacity(indices.len());
        for &index in indices {
            let link = self
                .nodes
                .get(index)
                .map(node_to_share_uri)
                .unwrap_or_default();
            if link.is_empty() {
                self.nodes_action_status = t("nodes.copy_error").into();
                cx.notify();
                return;
            }
            links.push(link);
        }
        if !links.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(links.join("\n")));
            self.nodes_action_status = t("nodes.copied").into();
            cx.notify();
        }
    }

    fn delete_checked(&mut self, cx: &mut Context<Self>) {
        let _edit = self.begin_live_catalog_edit();
        if self.proxy_running
            && self
                .active_proxy_node
                .is_some_and(|i| self.selected_node_indices.contains(&i))
        {
            self.stop_proxy(cx);
        }
        node_actions::remove_checked(
            &mut self.nodes,
            &self.selected_node_indices,
            &mut self.selected_node,
            &mut self.active_proxy_node,
        );
        self.clear_node_indices();
        if self.active_proxy_node.is_some() {
            self.refresh_live_catalog(cx);
        }
        self.schedule_persist(cx);
        cx.notify();
    }

    /// A refresh can reorder the catalog while the native prompt is open.
    /// Never delete from a different snapshot or selection.
    fn confirm_removal(
        &mut self,
        title: &str,
        detail: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        remove: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let generation = self.nodes_content_generation;
        let selection = self.selected_node_indices.clone();
        let answer = window.prompt(
            PromptLevel::Warning,
            title,
            Some(detail),
            &[
                PromptButton::cancel(t("rules.cancel")),
                PromptButton::new(t("nodes.delete")),
            ],
            cx,
        );
        cx.spawn(async move |weak, cx| {
            if let Ok(1) = answer.await {
                weak.update(cx, |this, cx| {
                    if generation != this.nodes_content_generation
                        || selection != this.selected_node_indices
                    {
                        if this.active_view == ActiveView::Config {
                            this.import_status = t("nodes.delete_changed").into();
                        } else {
                            this.nodes_action_status = t("nodes.delete_changed").into();
                        }
                        cx.notify();
                        return;
                    }
                    remove(this, cx);
                })
                .ok();
            }
        })
        .detach();
    }

    /// Arm a destructive action for its 3 s confirm window and schedule the
    /// auto-revert repaint. UI-only; the actual action runs on the 2nd click.
    /// Shared with the Config page ("Clear Nodes").
    pub(crate) fn arm_destructive_confirm(&self, slot: &'static AtomicU64, cx: &mut Context<Self>) {
        slot.store(now_millis(), Ordering::Relaxed);
        cx.notify();
        let handle = self.tokio_handle.clone();
        cx.spawn(async move |weak, cx| {
            // Must run inside the tokio runtime (via handle.spawn) because
            // gpui's own executor does not provide a tokio reactor.
            handle
                .spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(CONFIRM_WINDOW_MS + 50))
                        .await;
                })
                .await
                .ok();
            if !confirm_armed(slot) {
                slot.store(0, Ordering::Relaxed);
            }
            if let Ok(()) = weak.update(cx, |_, cx| cx.notify()) {}
        })
        .detach();
    }

    pub(crate) fn render_nodes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.show_share_panel {
            return div()
                .flex()
                .flex_col()
                .h_full()
                .min_h_0()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(self.page_header_v3(
                            "icons/nav-nodes.svg",
                            ACCENT(),
                            t("nodes.share"),
                            t("nodes.share_private"),
                        ))
                        .child(
                            tint_button("share-back", t("nav.nodes")).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.show_share_panel = false;
                                    this.lan_qr_visible = false;
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .id("share-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(self.render_share_panel(cx)),
                );
        }
        let layout = nodes_layout(window);
        let compact = matches!(layout, NodesLayout::Stack);
        let node_count = self.nodes.len();

        // Read and apply text filter
        let filter_text = self
            .node_filter_input
            .read(cx)
            .value()
            .trim()
            .to_lowercase();
        if filter_text != self.node_filter {
            self.node_filter = filter_text.clone();
        }

        let proto_filter = self.protocol_filter;
        let view = self.node_list_cache.prepare(
            &self.nodes,
            self.nodes_content_generation,
            self.nodes_generation,
            &filter_text,
            proto_filter,
            self.tag_filter.as_deref(),
        );
        let filtered_indices = view.indices;
        let present_protocols = view.protocols;
        let all_tags = view.tags;
        let node_filter_input = self.node_filter_input.clone();

        let cur_tag_filter = self.tag_filter.clone();

        let all_visible_checked = !filtered_indices.is_empty()
            && self.selected_node_indices.len() >= filtered_indices.len()
            && filtered_indices
                .iter()
                .all(|i| self.selected_node_indices.contains(i));

        div()
            .flex()
            .flex_col()
            .gap_3()
            .h_full()
            .min_h_0()
            .child(self.page_header_v3(
                "icons/nav-nodes.svg",
                ACCENT(),
                sockrocket_gui::i18n::t("nav.nodes"),
                sockrocket_gui::i18n::t("nodes.subtitle"),
            ))
            // --- Subscription bar (v3): collapsible glass panel ---
            .child(self.render_subs_bar(cx))
            // --- Batch action bar (v3): visible when nodes are checked ---
            .when(!self.selected_node_indices.is_empty(), |d| {
                let sel_count = self.selected_node_indices.len();
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded(px(10.0))
                        .bg(rgb(BG_PANEL()))
                        .child(
                            div()
                                .text_size(px(SMALL))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(TEXT_PRIMARY()))
                                .child(format!("{} {sel_count}", t("nodes.selected"))),
                        )
                        .child(div().flex_1().min_w(px(8.0)))
                        .child(
                            Button::new("batch-test-btn")
                                .xsmall()
                                .label(t("rules.test"))
                                .tooltip(t("nodes.test_tip"))
                                .disabled(!self.latency_testing.is_empty())
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.latency_testing.is_empty() {
                                        for i in this.selected_node_indices.clone() {
                                            this.test_node_latency(i, cx);
                                        }
                                    }
                                })),
                        )
                        .child(
                            Button::new("copy-share-btn")
                                .xsmall()
                                .label(t("nodes.copy_uri"))
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let mut indices: Vec<_> =
                                        this.selected_node_indices.iter().copied().collect();
                                    indices.sort_unstable();
                                    this.copy_node_links(&indices, cx);
                                })),
                        )
                        .child(
                            Button::new("copy-export-btn")
                                .xsmall()
                                .label(t("rules.export"))
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_share_panel = true;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("delete-selected-btn")
                                .xsmall()
                                .label(format!("{} ({sel_count})", t("nodes.delete")))
                                .tooltip(t("nodes.delete_tip"))
                                .danger()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_removal(
                                        t("nodes.delete_tip"),
                                        &format!("{} {sel_count}", t("nodes.selected")),
                                        window,
                                        cx,
                                        Self::delete_checked,
                                    );
                                })),
                        )
                        .child(
                            Button::new("deselect-all-btn")
                                .xsmall()
                                .label(t("rules.clear"))
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_node_indices.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            // --- Toolbar action feedback: alert strip, no popups (design-system §5.3) ---
            .when(!self.nodes_action_status.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(alert_strip(
                            status_alert_kind(&self.nodes_action_status),
                            self.nodes_action_status.clone(),
                        )))
                        .child(
                            Button::new("node-action-dismiss")
                                .xsmall()
                                .label("×")
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.nodes_action_status.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child({
                // Filter chips (v3 bordered chips): protocol + tag
                let mut row = div()
                    .id("node-filters")
                    .flex()
                    .flex_row()
                    .gap_1p5()
                    .flex_wrap()
                    .items_center()
                    .max_h(px(72.0))
                    .overflow_y_scroll();
                if !present_protocols.is_empty() {
                    let all_active = proto_filter.is_none();
                    row = row.child(v3_chip("proto-all", t("nodes.all"), all_active).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.protocol_filter = None;
                            cx.notify();
                        }),
                    ));
                    for proto_key in present_protocols.iter() {
                        let key: &'static str = proto_key;
                        let active = proto_filter == Some(key);
                        let display = match key {
                            "ss" => "SS",
                            "vmess" => "VM",
                            "vless" => "VL",
                            "trojan" => "TR",
                            "tuic" => "TUIC",
                            "hy2" => "HY",
                            _ => key,
                        };
                        let btn_id = format!("proto-{}", key);
                        row = row.child(
                            v3_chip(SharedString::from(btn_id), display, active).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.protocol_filter = Some(key);
                                    cx.notify();
                                }),
                            ),
                        );
                    }
                }
                // Tag filter chips (only if any tags exist)
                if !all_tags.is_empty() {
                    row = row.child(
                        div()
                            .w(px(1.0))
                            .h(px(16.0))
                            .bg(rgba(with_alpha(BORDER(), 0x99)))
                            .mx_1(),
                    );
                    let no_tag = cur_tag_filter.is_none();
                    row = row.child(v3_chip("tag-all", t("nodes.all_tags"), no_tag).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.tag_filter = None;
                            cx.notify();
                        }),
                    ));
                    for tag in all_tags.iter() {
                        let tag_clone = tag.clone();
                        let active = cur_tag_filter.as_deref() == Some(tag.as_str());
                        let btn_id = format!("tag-{}", tag);
                        row = row.child(
                            v3_chip(
                                SharedString::from(btn_id),
                                SharedString::from(format!("#{}", tag)),
                                active,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.tag_filter = Some(tag_clone.clone());
                                    cx.notify();
                                },
                            )),
                        );
                    }
                }

                let detail_panel = {
                    let selected = self
                        .selected_node
                        .and_then(|index| self.nodes.get(index).cloned().map(|node| (index, node)));
                    match selected {
                        Some((index, node)) => {
                            let panel = self.render_selected_node_details(&node, index, cx);
                            if compact {
                                panel
                                    .id("node-detail-stack")
                                    .max_h(px(280.0))
                                    .overflow_y_scroll()
                                    .into_any_element()
                            } else {
                                panel.into_any_element()
                            }
                        }
                        None if !compact => card()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .py_8()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(SMALL))
                                            .text_color(rgb(TEXT_SECONDARY()))
                                            .child(t("chrome.no_node")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(SMALL))
                                            .text_color(rgb(TEXT_MUTED()))
                                            .child(t("nodes.select")),
                                    ),
                            )
                            .into_any_element(),
                        None => div().into_any_element(),
                    }
                };

                let list_column = div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    // Toolbar wraps on narrow widths so actions stay reachable.
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .when(!compact, |d| d.max_w(px(320.0)))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .py(px(6.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(BG_HOVER()))
                                    .border_1()
                                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                                    .child(
                                        Icon::empty()
                                            .path("icons/search.svg")
                                            .with_size(ComponentSize::Size(px(14.0)))
                                            .text_color(rgb(TEXT_MUTED())),
                                    )
                                    .child(
                                        gpui_component::input::Input::new(&node_filter_input)
                                            .xsmall()
                                            .appearance(false)
                                            .w_full(),
                                    ),
                            )
                            .child(
                                Button::new("test-all-btn")
                                    .xsmall()
                                    .label(if self.latency_testing.is_empty() {
                                        t("nodes.quick")
                                    } else {
                                        t("nodes.loading")
                                    })
                                    .tooltip(t("nodes.quick_tip"))
                                    .disabled(!self.latency_testing.is_empty() || node_count == 0)
                                    .ghost()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.test_all_latency(cx)),
                                    ),
                            )
                            .child(
                                Button::new("real-latency-btn")
                                    .xsmall()
                                    .label(t("nodes.http"))
                                    .tooltip(t("nodes.test_http_tip"))
                                    .disabled(!self.latency_testing.is_empty() || node_count == 0)
                                    .ghost()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.test_all_real_latency(cx)
                                        }),
                                    ),
                            )
                            .child(
                                Button::new("sort-latency-btn")
                                    .xsmall()
                                    .label(t("nodes.sort"))
                                    .disabled(node_count < 2 || !self.latency_testing.is_empty())
                                    .ghost()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.sort_nodes_by_latency(cx)
                                        }),
                                    ),
                            )
                            .child(
                                Button::new("dedup-nodes-btn")
                                    .xsmall()
                                    .label(t("nodes.dedup"))
                                    .tooltip(t("nodes.dedup_tip"))
                                    .disabled(node_count < 2)
                                    .ghost()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.dedup_nodes_action(cx)),
                                    ),
                            )
                            .child(
                                Button::new("share-panel-btn")
                                    .xsmall()
                                    .label(t("nodes.share"))
                                    .when(self.lan_share_on, |b| b.primary())
                                    .when(!self.lan_share_on, |b| b.ghost())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_share_panel = true;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("delete-all-btn")
                                    .xsmall()
                                    .label(t("nodes.delete_all"))
                                    .disabled(node_count == 0)
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_removal(
                                            t("nodes.delete_all"),
                                            &format!("{} {node_count}", t("nav.nodes")),
                                            window,
                                            cx,
                                            Self::delete_all_nodes,
                                        );
                                    })),
                            ),
                    )
                    .when(node_count > 0, |d| d.child(row))
                    .child({
                        let hcell = |text: &str| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(MICRO))
                                .font_family(MONO_FONT)
                                .text_color(rgb(TEXT_MUTED()))
                                .child(text.to_string())
                        };
                        let show_type =
                            !compact && matches!(layout, NodesLayout::Split { detail_w: 240 });
                        let visible = filtered_indices.clone();
                        let header = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(rgba(with_alpha(BORDER(), 0x99)))
                            .child(
                                div()
                                    .w(px(20.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_center()
                                    .child(
                                        node_checkbox("select-all-btn", all_visible_checked)
                                            .tooltip(|window, cx| {
                                                gpui_component::tooltip::Tooltip::new(t(
                                                    "nodes.select_tip",
                                                ))
                                                .build(window, cx)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if all_visible_checked {
                                                    for i in visible.iter() {
                                                        this.selected_node_indices.remove(i);
                                                    }
                                                } else {
                                                    this.selected_node_indices
                                                        .extend(visible.iter().copied());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(hcell(&format!(
                                "{} ({}/{node_count})",
                                t("rules.group.node"),
                                filtered_indices.len()
                            )))
                            .when(show_type, |d| {
                                d.child(
                                    div()
                                        .w(px(62.0))
                                        .flex_shrink_0()
                                        .text_size(px(MICRO))
                                        .font_family(MONO_FONT)
                                        .text_color(rgb(TEXT_MUTED()))
                                        .text_center()
                                        .child(t("nodes.protocol")),
                                )
                            })
                            .child(
                                div()
                                    .w(if show_type { px(64.0) } else { px(56.0) })
                                    .flex_shrink_0()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(TEXT_MUTED()))
                                    .text_right()
                                    .child(t("nodes.latency")),
                            )
                            .child(div().w(px(48.0)).flex_shrink_0());

                        let body = if node_count == 0 {
                            empty_state(
                                t("nodes.empty"),
                                Some(
                                    Button::new("empty-add-subscription-btn")
                                        .xsmall()
                                        .label(t("home.import"))
                                        .primary()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.active_view = ActiveView::Config;
                                            this.config_tab = ConfigTab::ImportSubscription;
                                            cx.notify();
                                        }))
                                        .into_any_element(),
                                ),
                            )
                            .into_any_element()
                        } else if filtered_indices.is_empty() {
                            empty_state(
                                t("nodes.no_match"),
                                Some(
                                    tint_button("reset-filters", t("nodes.reset"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.protocol_filter = None;
                                            this.tag_filter = None;
                                            this.node_filter_input.update(cx, |state, cx| {
                                                state.set_value("", window, cx)
                                            });
                                            cx.notify();
                                        }))
                                        .into_any_element(),
                                ),
                            )
                            .into_any_element()
                        } else {
                            let indices = filtered_indices.clone();
                            let hide_type = !show_type;
                            uniform_list(
                                "node-uniform-list",
                                indices.len(),
                                cx.processor(
                                    move |this, range: std::ops::Range<usize>, _window, cx| {
                                        let indices = indices.clone();
                                        range
                                            .map(|row| {
                                                let node_index = indices[row];
                                                this.render_node_item(node_index, hide_type, cx)
                                                    .into_any_element()
                                            })
                                            .collect::<Vec<_>>()
                                    },
                                ),
                            )
                            .flex_1()
                            .min_h_0()
                            .into_any_element()
                        };

                        card()
                            .p_0()
                            .gap_0()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .when(node_count > 0, |d| d.child(header))
                            .child(
                                div()
                                    .id("node-table-body")
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .child(body),
                            )
                    });

                match layout {
                    NodesLayout::Split { detail_w } => div()
                        .flex()
                        .flex_row()
                        .gap_3()
                        .flex_1()
                        .min_h_0()
                        .child(list_column)
                        .child(
                            div()
                                .id("node-detail-pane")
                                .w(px(detail_w as f32))
                                .flex_shrink_0()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(detail_panel),
                        ),
                    NodesLayout::Stack => div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .flex_1()
                        .min_h_0()
                        .child(list_column)
                        .when(self.selected_node.is_some(), |d| {
                            d.child(div().w_full().flex_shrink_0().child(detail_panel))
                        }),
                }
            })
    }

    /// Export & LAN share panel (toggled from the Nodes toolbar).
    pub(crate) fn render_share_panel(&mut self, cx: &mut Context<Self>) -> Div {
        let export_format = self.export_format;
        let export_status = self.export_status.clone();
        let scope_label = self.export_scope_label();
        let lan_on = self.lan_share_on;
        let lan_format = self.lan_share_format;
        let lan_status = self.lan_share_status.clone();
        let lan_url = self.lan_share_url();
        let shared_count = self
            .share_state
            .read()
            .map(|state| state.nodes.len())
            .unwrap_or(0);
        let lan_ip_missing = self.lan_ip.is_none();
        let port_input = self.lan_share_port_input.clone();

        card()
            // --- Export subscription ---
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(section_label(t("nodes.export")))
                            .child(
                                div()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(format!("({})", scope_label)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                tab_button(
                                    "export-fmt-v2ray",
                                    "V2Ray base64",
                                    export_format == SubscriptionFormat::V2ray,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.export_format = SubscriptionFormat::V2ray;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                tab_button(
                                    "export-fmt-clash",
                                    "Clash YAML",
                                    export_format == SubscriptionFormat::Clash,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.export_format = SubscriptionFormat::Clash;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new("export-copy-btn")
                                    .xsmall()
                                    .label(t("nodes.copy"))
                                    .tooltip(t("nodes.copy"))
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.copy_export_to_clipboard(cx);
                                    })),
                            )
                            .child(
                                Button::new("export-save-btn")
                                    .xsmall()
                                    .label(t("nodes.save_file"))
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_export_to_file(cx);
                                    })),
                            ),
                    )
                    .when_some(self.export_saved_path.clone(), |d, path| {
                        d.child(
                            Button::new("export-reveal")
                                .xsmall()
                                .label(t("nodes.reveal"))
                                .ghost()
                                .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path))),
                        )
                    })
                    .when(!export_status.is_empty(), |d| {
                        d.child(alert_strip(
                            status_alert_kind(&export_status),
                            export_status,
                        ))
                    }),
            )
            // --- Divider ---
            .child(hairline())
            // --- LAN share ---
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(section_label(t("nodes.lan")))
                            .child(
                                Button::new("lan-share-toggle-btn")
                                    .xsmall()
                                    .label(if lan_on {
                                        t("nodes.stop")
                                    } else {
                                        t("nodes.start")
                                    })
                                    .tooltip(t("nodes.share_hint"))
                                    .when(lan_on, |b| b.danger())
                                    .when(!lan_on, |b| b.primary())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_lan_share(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(t("nodes.port")),
                            )
                            .child(
                                div().w(px(72.0)).child(
                                    gpui_component::input::Input::new(&port_input)
                                        .xsmall()
                                        .w_full()
                                        .disabled(lan_on),
                                ),
                            )
                            .child(
                                tab_button(
                                    "lan-fmt-clash",
                                    "Clash",
                                    lan_format == SubscriptionFormat::Clash,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_lan_share_format(SubscriptionFormat::Clash, cx);
                                    },
                                )),
                            )
                            .child(
                                tab_button(
                                    "lan-fmt-v2ray",
                                    "V2Ray",
                                    lan_format == SubscriptionFormat::V2ray,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_lan_share_format(SubscriptionFormat::V2ray, cx);
                                    },
                                )),
                            ),
                    )
                    .when(!lan_status.is_empty(), |d| {
                        d.child(alert_strip(status_alert_kind(&lan_status), lan_status))
                    })
                    .child(
                        div()
                            .text_size(px(SMALL))
                            .text_color(rgb(TEXT_SECONDARY()))
                            .child(t("nodes.share_hint")),
                    )
                    .when_some(lan_url, |d, url| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(mini_badge(
                                    format!("{} {shared_count}", t("nodes.share_scope")),
                                    ACCENT(),
                                ))
                                .child(
                                    Button::new("lan-copy-url-btn")
                                        .xsmall()
                                        .label(t("nodes.copy_url"))
                                        .ghost()
                                        .on_click(cx.listener({
                                            let url = url.clone();
                                            move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    url.clone(),
                                                ));
                                                this.lan_share_status = t("nodes.copied").into();
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("lan-show-qr-btn")
                                        .xsmall()
                                        .ghost()
                                        .label(if self.lan_qr_visible {
                                            t("nodes.hide_qr")
                                        } else {
                                            t("nodes.show_qr")
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.lan_qr_visible = !this.lan_qr_visible;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(lan_ip_missing, |d| {
                            d.child(alert_strip(AlertKind::Warning, t("nodes.share_local")))
                        })
                        .when(self.lan_qr_visible, |d| {
                            if let Some(qr) = render_qr(&url, 3.0) {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_2()
                                        .child(qr)
                                        .child(
                                            div()
                                                .text_size(px(MICRO))
                                                .text_color(rgb(TEXT_MUTED()))
                                                .child(t("nodes.share_scan")),
                                        ),
                                )
                            } else {
                                d.child(alert_strip(AlertKind::Warning, t("nodes.qr_error")))
                            }
                        })
                    }),
            )
    }

    fn node_status(&self, index: usize) -> Option<(&'static str, u32)> {
        if !self.proxy_running || self.active_proxy_node != Some(index) {
            return None;
        }
        Some(if self.proxy_verifying {
            (t("status.verifying"), ACCENT())
        } else if self.proxy_verified && self.proxy_mode == sockrocket_core::ProxyMode::Direct {
            (t("chrome.mode.direct"), TEXT_MUTED())
        } else if self.proxy_verified {
            (t("status.connected"), SUCCESS())
        } else {
            (t("nodes.failed"), DANGER())
        })
    }

    pub(crate) fn render_node_item(
        &mut self,
        index: usize,
        hide_type: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let node = &self.nodes[index];
        let is_selected = self.selected_node == Some(index);
        let is_active = self.node_status(index).is_some();
        let name = node.name.clone();
        let proto_short = protocol_short_name(&node.protocol);
        let is_testing = self.latency_testing.contains(&index);
        let is_failed = self.latency_failed.contains(&index);
        // Classified failure reason (timeout / server unreachable / …) for the badge
        // tooltip; a failed node must never show a latency number.
        let fail_reason = self
            .latency_fail_reason
            .get(&index)
            .map(|k| k.badge_label())
            .unwrap_or("Unknown error");
        let latency_color = node
            .latency_ms
            .map(|ms| rgb(latency_color(ms as u64)))
            .unwrap_or(rgb(TEXT_MUTED()));

        let bg = if is_active {
            rgba(with_alpha(ACCENT(), 0x14))
        } else if is_selected {
            rgba(with_alpha(BG_ACTIVE_ROW(), 0x99))
        } else {
            rgba(0x00000000u32)
        };

        // Row actions are revealed on hover via group_hover styles — no
        // cx.notify round-trip per mouse enter/leave.
        let row_group = SharedString::from(format!("node-row-{}", index));

        div()
            .id(SharedString::from(format!("node-{}", index)))
            .group(row_group.clone())
            // uniform_list lays items out shrink-to-fit, so the row must
            // claim the full width explicitly — otherwise the TYPE/LATENCY
            // cells hug the name and drift out of alignment with the header.
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(rgba(with_alpha(BORDER(), 0x66)))
            .bg(bg)
            .cursor_pointer()
            .hover(|s| s.bg(rgb(BG_HOVER())))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if this.selected_node != Some(index) {
                    this.qr_expanded_node = None;
                    this.editing_node_index = None;
                }
                if event.click_count() == 2 {
                    this.switch_to_node(index, cx);
                } else {
                    this.select_node(index, cx);
                }
            }))
            // Column 1: selection checkbox (v3: w-5 centered)
            .child(
                div()
                    .w(px(20.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .justify_center()
                    .child({
                        node_checkbox(
                            ("node-check", index),
                            self.selected_node_indices.contains(&index),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.selected_node_indices.remove(&index) {
                                this.selected_node_indices.insert(index);
                            }
                            cx.notify();
                        }))
                    }),
            )
            // Keep the row height fixed for the virtualized list.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(SMALL))
                            .font(localized_font())
                            .font_weight(if is_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if is_active { ACCENT() } else { TEXT_PRIMARY() }))
                            .truncate()
                            .child(name),
                    )
                    .when_some(self.node_status(index), |d, (label, color)| {
                        d.child(mini_badge(label, color))
                    })
                    // Narrow layout: fold TYPE into the name row as a small badge.
                    .when(hide_type, |d| {
                        d.child(mini_badge(proto_short, proto_badge_color(proto_short)))
                    }),
            )
            // Column 4: protocol badge (hidden on narrow — shown next to name)
            .when(!hide_type, |d| {
                d.child(
                    div()
                        .w(px(62.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .justify_center()
                        .child(mini_badge(proto_short, proto_badge_color(proto_short))),
                )
            })
            // Latency and failure details
            .child(
                div()
                    .w(if hide_type { px(56.0) } else { px(64.0) })
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .justify_end()
                    .gap_1()
                    .child(if is_testing {
                        // 1 Hz blink driven by the UI heartbeat (which repaints
                        // the Nodes page while latency tests are in-flight).
                        // The previous infinite `with_animation` pulse forced a
                        // full-window repaint at display refresh rate for the
                        // entire duration of a batch latency test.
                        let blink_on = (now_millis() / 1000).is_multiple_of(2);
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .w(px(5.0))
                                    .h(px(5.0))
                                    .rounded_full()
                                    .bg(rgb(ACCENT()))
                                    .opacity(if blink_on { 1.0 } else { 0.25 }),
                            )
                            .child(
                                div()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child("…"),
                            )
                            .into_any_element()
                    } else {
                        match node.latency_ms {
                            Some(ms) => div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(SMALL))
                                        .font_family(MONO_FONT)
                                        .text_color(latency_color)
                                        .child(format!("{}", ms)),
                                )
                                .child(
                                    div()
                                        .text_size(px(MICRO))
                                        .font_family(MONO_FONT)
                                        .text_color(rgb(TEXT_MUTED()))
                                        .child("ms"),
                                )
                                .into_any_element(),
                            None => {
                                if is_failed {
                                    // Keep the badge short on narrow windows.
                                    div()
                                        .id(SharedString::from(format!("node-fail-{}", index)))
                                        .child(mini_badge(t("nodes.failed"), DANGER()))
                                        .tooltip(move |window, cx| {
                                            gpui_component::tooltip::Tooltip::new(format!(
                                                "{} · {}",
                                                t("nodes.failed"),
                                                fail_reason
                                            ))
                                            .build(window, cx)
                                        })
                                        .into_any_element()
                                } else {
                                    div()
                                        .text_size(px(MICRO))
                                        .font_family(MONO_FONT)
                                        .text_color(latency_color)
                                        .child("---")
                                        .into_any_element()
                                }
                            }
                        }
                    }),
            )
            // Row actions (v2: revealed on hover — use / copy URI / delete, SVG icons)
            .child(
                div()
                    .w(px(48.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_1()
                    .invisible()
                    .group_hover(row_group, |s| s.visible())
                    .child(
                        div()
                            .id(SharedString::from(format!("node-use-{}", index)))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .child(
                                Icon::empty()
                                    .path("icons/bolt.svg")
                                    .with_size(ComponentSize::Size(px(12.0)))
                                    .text_color(rgb(TEXT_MUTED())),
                            )
                            .hover(|s| s.text_color(rgb(ACCENT())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.switch_to_node(index, cx);
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("node-copy-{}", index)))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .child(
                                Icon::empty()
                                    .path("icons/copy.svg")
                                    .with_size(ComponentSize::Size(px(12.0)))
                                    .text_color(rgb(TEXT_MUTED())),
                            )
                            .hover(|s| s.text_color(rgb(ACCENT())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_node_links(&[index], cx);
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("node-del-{}", index)))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .child(
                                Icon::empty()
                                    .path("icons/x.svg")
                                    .with_size(ComponentSize::Size(px(12.0)))
                                    .text_color(rgb(TEXT_MUTED())),
                            )
                            .hover(|s| s.text_color(rgb(DANGER())))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if let Some(name) = this.nodes.get(index).map(|n| n.name.clone()) {
                                    this.confirm_removal(
                                        t("nodes.delete_confirm"),
                                        &name,
                                        window,
                                        cx,
                                        move |this, cx| this.delete_node(index, cx),
                                    );
                                }
                            })),
                    ),
            )
    }

    /// v3 collapsible subscription bar at the top of the Nodes page.
    /// Header shows sub/node counts; expanding lists each subscription with
    /// node count, last-refresh time and a refresh button.
    pub(crate) fn render_subs_bar(&mut self, cx: &mut Context<Self>) -> Div {
        let sub_count = self.subscriptions.len();
        let node_count = self.nodes.len();
        let open = SUBS_BAR_OPEN.load(Ordering::Relaxed);

        let mut panel = card().p_0().gap_0().child(
            div()
                .id("subs-bar-toggle")
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px(px(14.0))
                .py_2p5()
                .cursor_pointer()
                .rounded(px(12.0))
                .hover(|s| s.bg(rgba(with_alpha(BG_HOVER(), 0x66))))
                .on_click(cx.listener(|_, _, _, cx| {
                    let open = SUBS_BAR_OPEN.load(Ordering::Relaxed);
                    SUBS_BAR_OPEN.store(!open, Ordering::Relaxed);
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(SMALL))
                        .text_color(rgb(TEXT_MUTED()))
                        .child(if open { "▾" } else { "▸" }),
                )
                .child(
                    div()
                        .text_size(px(SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(TEXT_PRIMARY()))
                        .child(t("nav.subscriptions")),
                )
                .child(
                    div()
                        .text_size(px(TINY))
                        .font_family(MONO_FONT)
                        .text_color(rgb(TEXT_MUTED()))
                        .child(format!("{sub_count} · {} {node_count}", t("nav.nodes"))),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .id("subs-bar-manage")
                        .cursor_pointer()
                        .text_size(px(TINY))
                        .text_color(rgb(ACCENT()))
                        .hover(|s| s.text_color(rgb(TEXT_ACCENT())))
                        .child(t("nodes.manage"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.active_view = ActiveView::Config;
                            this.config_tab = ConfigTab::ImportSubscription;
                            cx.notify();
                        })),
                ),
        );

        if open {
            let mut body = div()
                .flex()
                .flex_col()
                .gap_2()
                .border_t_1()
                .border_color(rgba(with_alpha(BORDER(), 0x99)))
                .px(px(14.0))
                .py_2p5();
            if sub_count == 0 {
                body = body.child(
                    div()
                        .text_size(px(SMALL))
                        .text_color(rgb(TEXT_MUTED()))
                        .child(t("nodes.no_subs")),
                );
            }
            let counts = node_actions::subscription_counts(&self.nodes);
            for (i, sub) in self.subscriptions.iter().enumerate() {
                let last_updated = Self::format_last_updated(sub.last_updated);
                let name = node_actions::subscription_name(sub, i);
                let sub_url = sub.url.clone();
                let sub_nodes = counts.get(&sub.url).copied().unwrap_or(0);
                let is_refreshing = self.refreshing_subscriptions.contains(&sub.url);
                body = body.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2p5()
                        .px_2p5()
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(rgba(with_alpha(BG_HOVER(), 0x80)))
                        .border_1()
                        .border_color(rgba(with_alpha(BORDER(), 0x99)))
                        .child(status_dot(if is_refreshing {
                            ACCENT()
                        } else if sub_nodes == 0 {
                            TEXT_MUTED()
                        } else {
                            SUCCESS()
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(SMALL))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(TEXT_PRIMARY()))
                                        .overflow_x_hidden()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_size(px(TINY))
                                        .font_family(MONO_FONT)
                                        .text_color(rgb(TEXT_MUTED()))
                                        .child(format!(
                                            "{} {sub_nodes} · {last_updated}",
                                            t("nav.nodes")
                                        )),
                                ),
                        )
                        .child(
                            Button::new(("subs-bar-copy", i))
                                .xsmall()
                                .label(t("nodes.copy"))
                                .tooltip(t("nodes.copy_url"))
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        sub_url.clone(),
                                    ));
                                    this.import_status = t("nodes.copied").to_string();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("subs-bar-refresh", i))
                                .xsmall()
                                .label(t("nodes.refresh"))
                                .tooltip(t("nodes.refresh"))
                                .ghost()
                                .loading(is_refreshing)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.refresh_subscription(i, cx);
                                })),
                        ),
                );
            }
            panel = panel.child(
                div()
                    .id("subs-bar-items")
                    .max_h(px(144.0))
                    .overflow_y_scroll()
                    .child(body)
                    .when(!self.import_status.is_empty(), |d| {
                        d.child(alert_strip(
                            status_alert_kind(&self.import_status),
                            self.import_status.clone(),
                        ))
                    }),
            );
        }

        panel
    }

    pub(crate) fn render_subscription_list(&mut self, cx: &mut Context<Self>) -> Div {
        let sub_count = self.subscriptions.len();
        let section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(section_label(t("nav.subscriptions")))
                    .child(
                        div()
                            .text_size(px(MICRO))
                            .font_family(MONO_FONT)
                            .text_color(rgb(TEXT_MUTED()))
                            .child(format!("{}", sub_count)),
                    )
                    .when(sub_count > 1, |d| {
                        d.child(div().flex_1()).child(
                            Button::new("refresh-all")
                                .xsmall()
                                .ghost()
                                .label(t("nodes.refresh_all"))
                                .disabled(!self.refreshing_subscriptions.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    for i in 0..this.subscriptions.len() {
                                        this.refresh_subscription(i, cx);
                                    }
                                })),
                        )
                    }),
            )
            .child(hairline());

        if sub_count == 0 {
            return section.child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_MUTED()))
                    .child(t("nodes.no_subs")),
            );
        }

        let mut rows = div().flex().flex_col();
        let counts = node_actions::subscription_counts(&self.nodes);
        for (i, sub) in self.subscriptions.iter().enumerate() {
            let last_updated = Self::format_last_updated(sub.last_updated);
            let interval_label = match sub.refresh_interval_hours {
                0 => t("config.off").to_string(),
                1 => "1h".to_string(),
                h => format!("{}h", h),
            };
            let url_display = node_actions::subscription_label(&sub.url);
            let name = node_actions::subscription_name(sub, i);
            let sub_url = sub.url.clone();
            let node_count = counts.get(&sub.url).copied().unwrap_or(0);
            let is_refreshing = self.refreshing_subscriptions.contains(&sub.url);
            let editing = self.editing_sub_index == Some(i);

            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px_2()
                .py_2()
                .border_b_1()
                .border_color(rgba(with_alpha(BORDER(), 0x99)))
                .hover(|s| s.bg(rgb(BG_HOVER())));

            if editing {
                row = row
                    .child(
                        div().flex_1().min_w_0().child(
                            gpui_component::input::Input::new(&self.sub_rename_input)
                                .xsmall()
                                .w_full(),
                        ),
                    )
                    .child(
                        Button::new(("sub-rename-save", i))
                            .xsmall()
                            .label(sockrocket_gui::i18n::t("subs.rename.save").to_string())
                            .tooltip(t("rules.save"))
                            .primary()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_sub_rename(cx);
                            })),
                    )
                    .child(
                        Button::new(("sub-rename-cancel", i))
                            .xsmall()
                            .label(sockrocket_gui::i18n::t("rules.cancel").to_string())
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel_sub_rename(cx);
                            })),
                    );
            } else {
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id(("sub-name", i))
                                            .cursor_pointer()
                                            .text_size(px(SMALL))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(TEXT_PRIMARY()))
                                            .hover(|s| s.text_color(rgb(TEXT_ACCENT())))
                                            .min_w_0()
                                            .truncate()
                                            .child(name.clone())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.begin_sub_rename(i, window, cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(MICRO))
                                            .font_family(MONO_FONT)
                                            .text_color(rgb(TEXT_MUTED()))
                                            .child(format!("{} {node_count}", t("nav.nodes"))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(MICRO))
                                            .font_family(MONO_FONT)
                                            .text_color(rgb(TEXT_MUTED()))
                                            .overflow_x_hidden()
                                            .child(url_display),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(MICRO))
                                            .font_family(MONO_FONT)
                                            .text_color(rgb(TEXT_MUTED()))
                                            .child(if is_refreshing {
                                                t("nodes.refreshing").to_string()
                                            } else {
                                                format!("· {}", last_updated)
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(("sub-rename-btn", i))
                                    .xsmall()
                                    .label("✎".to_string())
                                    .tooltip(sockrocket_gui::i18n::t("subs.rename.tip").to_string())
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_sub_rename(i, window, cx);
                                    })),
                            )
                            .child(
                                Button::new(("interval-btn", i))
                                    .xsmall()
                                    .label(format!(
                                        "{} {interval_label}",
                                        t("nodes.refresh_interval")
                                    ))
                                    .tooltip(t("nodes.interval_tip"))
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cycle_refresh_interval(i, cx);
                                    })),
                            )
                            .child(
                                Button::new(("copy-sub-url-btn", i))
                                    .xsmall()
                                    .label(t("nodes.copy"))
                                    .tooltip(t("nodes.copy_url"))
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            sub_url.clone(),
                                        ));
                                        this.import_status = t("nodes.copied").to_string();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("refresh-sub-btn", i))
                                    .xsmall()
                                    .label(t("nodes.refresh"))
                                    .tooltip(t("nodes.refresh"))
                                    .ghost()
                                    .loading(is_refreshing)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.refresh_subscription(i, cx);
                                    })),
                            )
                            .child(
                                Button::new(("delete-sub-btn", i))
                                    .xsmall()
                                    .label("×".to_string())
                                    .tooltip(t("nodes.unsubscribe"))
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_removal(
                                            t("nodes.unsubscribe"),
                                            &name,
                                            window,
                                            cx,
                                            move |this, cx| this.delete_subscription(i, cx),
                                        );
                                    })),
                            ),
                    );
            }
            rows = rows.child(row);
        }
        section.child(rows)
    }

    pub(crate) fn render_selected_node_details(
        &mut self,
        node: &Node,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let (status, status_color) = self
            .node_status(index)
            .unwrap_or((t("nodes.selected"), ACCENT()));

        // A node with no latency is either untested or known-unreachable. Say
        // which, so a dead node never looks like one that simply hasn't been
        // measured yet. Failed nodes carry the classified reason (timeout /
        // server unreachable / TLS handshake failed / protocol error) in the status line.
        let latency_str = node
            .latency_ms
            .map(|ms| format!("{} ms", ms))
            .unwrap_or_else(|| {
                if self.latency_failed.contains(&index) {
                    let reason = self
                        .latency_fail_reason
                        .get(&index)
                        .map(|k| k.badge_label())
                        .unwrap_or("Unknown error");
                    format!("{} · {reason}", t("nodes.failed"))
                } else {
                    t("nodes.untested").to_string()
                }
            });

        let latency_color = node
            .latency_ms
            .map(|ms| latency_color(ms as u64))
            .unwrap_or(if self.latency_failed.contains(&index) {
                DANGER()
            } else {
                TEXT_MUTED()
            });

        let sources = subscription_sources(node);
        let sub_names = self
            .subscriptions
            .iter()
            .enumerate()
            .filter(|(_, sub)| sources.contains(&sub.url))
            .map(|(index, sub)| node_actions::subscription_name(sub, index))
            .collect::<Vec<_>>()
            .join(", ");
        let sub_source = (!sub_names.is_empty()).then_some(sub_names);
        let udp_enabled = node.protocol.supports_udp();

        let is_active = self.node_status(index).is_some();
        let is_editing = self.editing_node_index == Some(index);
        let qr_expanded = self.qr_expanded_node == Some(index);
        let node_rename_input = self.node_rename_input.clone();
        let node_tag_input = self.node_tag_input.clone();
        let node_tags = node.tags.clone();
        let proto_short = protocol_short_name(&node.protocol);
        let is_testing_latency = self.latency_testing.contains(&index);

        // A skipped certificate check should not appear as a green success.
        let security = security_summary(node);
        let security_color = if let Some(tls) = node
            .transport
            .as_ref()
            .and_then(|transport| transport.tls.as_ref())
            && tls.skip_cert_verify
        {
            WARNING()
        } else if security == "Default" {
            TEXT_MUTED()
        } else {
            SUCCESS()
        };

        // XTLS flow (VLESS only, real data from the protocol variant).
        let flow: Option<String> = match &node.protocol {
            ProxyProtocol::VLess { flow, .. } => flow.clone(),
            _ => None,
        };

        card()
            .gap_3()
            // v2: section label
            .child(section_label(t("nodes.details")))
            // v2: node name (BODY medium) + sub info (MICRO muted) + status
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(px(BODY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(TEXT_PRIMARY()))
                                    .font(localized_font())
                                    .overflow_x_hidden()
                                    .child(node.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(format!(
                                        "{} · {}",
                                        protocol_name(&node.protocol),
                                        latency_str
                                    )),
                            ),
                    )
                    .child(status_dot(status_color))
                    .child(
                        div()
                            .text_size(px(SMALL))
                            .text_color(rgb(status_color))
                            .child(status),
                    ),
            )
            .when(is_editing, |card| {
                card.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .items_center()
                        .child(
                            div().flex_1().child(
                                gpui_component::input::Input::new(&node_rename_input)
                                    .xsmall()
                                    .w_full(),
                            ),
                        )
                        .child(
                            Button::new("rename-confirm-btn")
                                .xsmall()
                                .label(t("rules.save"))
                                .tooltip(t("rules.save"))
                                .primary()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let new_name =
                                        this.node_rename_input.read(cx).value().trim().to_string();
                                    if new_name.is_empty()
                                        || this
                                            .nodes
                                            .iter()
                                            .enumerate()
                                            .any(|(i, n)| i != index && n.name == new_name)
                                    {
                                        this.nodes_action_status = t("nodes.name_invalid").into();
                                        cx.notify();
                                        return;
                                    }
                                    if let Some(n) = this.nodes.get_mut(index) {
                                        n.name = new_name;
                                        this.nodes_action_status.clear();
                                        this.schedule_persist(cx);
                                    }
                                    this.editing_node_index = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // v2 key/value detail list
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0()
                    // Protocol: value rendered as a colored mini badge.
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .py_0p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(t("nodes.protocol")),
                            )
                            .child(mini_badge(proto_short, proto_badge_color(proto_short))),
                    )
                    .child(kv_row(t("nodes.server"), node.server.clone()))
                    .child(kv_row(t("nodes.port"), node.port.to_string()))
                    .child(
                        // Latency keeps its semantic color, so it uses a kv-style
                        // row with a custom value color instead of `kv_row`.
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .py_0p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(t("nodes.latency")),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(latency_color))
                                    .child(latency_str),
                            ),
                    )
                    .when_some(flow, |d, f| d.child(kv_row("Flow", f)))
                    .child(kv_row(t("nodes.transport"), node_transport_summary(node)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .py_0p5()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(SMALL))
                                    .text_color(rgb(TEXT_MUTED()))
                                    .child(t("nodes.security")),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(MICRO))
                                    .font_family(MONO_FONT)
                                    .text_color(rgb(security_color))
                                    .child(security),
                            ),
                    )
                    .child(kv_row(t("nodes.auth"), auth_summary(&node.protocol)))
                    .child(kv_row(
                        "UDP",
                        if udp_enabled {
                            t("config.on")
                        } else {
                            t("config.off")
                        },
                    ))
                    .when_some(sub_source, |d, name| {
                        d.child(kv_row(t("nav.subscriptions"), name))
                    }),
            )
            // v2 actions: Test Latency (cyan tint) / Copy URI / Show QR / Connect.
            .child(hairline())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when(
                        is_active && !self.proxy_verified && !self.proxy_verifying,
                        |d| {
                            d.child(
                                tint_button("node-retry", t("home.retry"))
                                    .w_full()
                                    .justify_center()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.retry_validation(cx)),
                                    ),
                            )
                        },
                    )
                    .child(if is_active {
                        // Full-width danger-tint disconnect.
                        div()
                            .id("deactivate-btn")
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_center()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .border_1()
                            .bg(rgba(with_alpha(DANGER(), 0x1a)))
                            .border_color(rgba(with_alpha(DANGER(), 0x33)))
                            .text_size(px(SMALL))
                            .text_color(rgb(DANGER()))
                            .hover(|s| s.bg(rgba(with_alpha(DANGER(), 0x33))))
                            .child(if self.proxy_verifying {
                                t("home.cancel")
                            } else {
                                t("home.disconnect")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_proxy(cx);
                            }))
                            .into_any_element()
                    } else {
                        tint_button(
                            "activate-btn",
                            if self.proxy_running {
                                t("nodes.switch")
                            } else {
                                t("home.connect")
                            },
                        )
                        .w_full()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.switch_to_node(index, cx);
                        }))
                        .into_any_element()
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .child(
                                div().flex_1().child(
                                    tint_button(
                                        "test-lat-btn",
                                        if is_testing_latency {
                                            t("nodes.loading")
                                        } else {
                                            t("rules.test")
                                        },
                                    )
                                    .w_full()
                                    .justify_center()
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.test_node_latency(index, cx);
                                        },
                                    )),
                                ),
                            )
                            .child(
                                div().flex_1().child(
                                    Button::new("copy-uri-btn")
                                        .xsmall()
                                        .label(t("nodes.copy_uri"))
                                        .tooltip(t("nodes.copy_uri"))
                                        .ghost()
                                        .w_full()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_node_links(&[index], cx);
                                        })),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .child(
                                div().flex_1().child(
                                    Button::new("node-qr-btn")
                                        .xsmall()
                                        .label(if qr_expanded {
                                            t("nodes.hide_qr")
                                        } else {
                                            t("nodes.show_qr")
                                        })
                                        .when(qr_expanded, |b| b.primary())
                                        .when(!qr_expanded, |b| b.ghost())
                                        .w_full()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.qr_expanded_node =
                                                if this.qr_expanded_node == Some(index) {
                                                    None
                                                } else {
                                                    Some(index)
                                                };
                                            cx.notify();
                                        })),
                                ),
                            )
                            .child(div().flex_1().child(if is_editing {
                                Button::new("rename-cancel-btn")
                                    .xsmall()
                                    .label(t("rules.cancel"))
                                    .ghost()
                                    .w_full()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.editing_node_index = None;
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            } else {
                                Button::new("rename-btn")
                                    .xsmall()
                                    .label(t("nodes.rename"))
                                    .ghost()
                                    .w_full()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.editing_node_index = Some(index);
                                        let current_name = this
                                            .nodes
                                            .get(index)
                                            .map(|n| n.name.clone())
                                            .unwrap_or_default();
                                        this.node_rename_input.update(cx, |state, cx| {
                                            state.set_value(current_name, window, cx);
                                        });
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            })),
                    ),
            )
            // Tags section
            .child(hairline())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(section_label(t("nodes.tags")))
                    .when(!node_tags.is_empty(), |d| {
                        let mut tag_row = div().flex().flex_row().gap_1().flex_wrap();
                        for tag in &node_tags {
                            let tag_clone = tag.clone();
                            tag_row =
                                tag_row.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .px_1()
                                        .py(px(1.0))
                                        .rounded(px(3.0))
                                        .border_1()
                                        .border_color(rgba(with_alpha(BORDER(), 0x99)))
                                        .child(
                                            div()
                                                .text_size(px(MICRO))
                                                .font_family(MONO_FONT)
                                                .text_color(rgb(TEXT_SECONDARY()))
                                                .child(format!("#{}", tag)),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "del-tag-{}",
                                                tag_clone
                                            )))
                                            .xsmall()
                                            .label("×".to_string())
                                            .ghost()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(n) = this.nodes.get_mut(index) {
                                                    n.tags.retain(|t| t != &tag_clone);
                                                }
                                                this.schedule_persist(cx);
                                                cx.notify();
                                            })),
                                        ),
                                );
                        }
                        d.child(tag_row)
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .items_center()
                            .child(
                                div().flex_1().min_w_0().child(
                                    gpui_component::input::Input::new(&node_tag_input)
                                        .xsmall()
                                        .w_full(),
                                ),
                            )
                            .child(
                                Button::new("add-tag-btn")
                                    .xsmall()
                                    .label(t("rules.add"))
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tag =
                                            this.node_tag_input.read(cx).value().trim().to_string();
                                        if tag.is_empty() {
                                            return;
                                        }
                                        if let Some(n) = this.nodes.get_mut(index)
                                            && !n.tags.contains(&tag)
                                        {
                                            n.tags.push(tag);
                                        }
                                        this.node_tag_input.update(cx, |s, cx| {
                                            s.set_value("", window, cx);
                                        });
                                        this.schedule_persist(cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Collapsible QR section
            .when(qr_expanded, |card| {
                let share_uri = node_to_share_uri(node);
                // Keep the credential-bearing URI off-screen. Bound QR size to
                // the narrowest detail pane so large protocol links stay scannable.
                let qr = render_qr_fitted(&share_uri, 4.0, 164.0);
                if let Some(qr) = qr {
                    card.child(hairline())
                        .child(div().flex().justify_center().child(qr))
                        .child(
                            div()
                                .text_size(px(MICRO))
                                .text_color(rgb(TEXT_MUTED()))
                                .child(t("nodes.share_private")),
                        )
                } else {
                    card.child(alert_strip(AlertKind::Warning, t("nodes.qr_error")))
                }
            })
    }
}
