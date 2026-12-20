// === Command palette (Ctrl+K overlay) ===
// Search across pages, actions and nodes without materializing a full catalog.
// Rendered as a deferred full-window overlay so it paints above all pages.

use super::chrome::{NAV_ITEMS, shortcut_label};
use crate::app::*;
use crate::theme::*;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use sockrocket_gui::i18n::{matches_query, t};

const PAGE_SIZE: usize = 8;

impl AppState {
    /// All consumers use the same list order, including Enter and arrow keys.
    /// Lazily build labels so a large subscription does not allocate a full
    /// list of node names and latency strings on every keystroke.
    fn palette_items<'a>(&'a self, query: &'a str) -> impl Iterator<Item = PaletteItem> + 'a {
        let pages = NAV_ITEMS
            .iter()
            .filter(move |(key, ..)| {
                matches_query(key, query) || key.trim_start_matches("nav.").contains(query)
            })
            .map(|(key, shortcut, _, view)| PaletteItem {
                kind: "page",
                label: t(key).to_string(),
                hint: shortcut_label(shortcut),
                target: PaletteTarget::View(view.clone()),
            });
        let actions = [
            (
                if self.proxy_running {
                    "home.disconnect"
                } else {
                    "home.connect"
                },
                "Ctrl+Shift+C",
                PaletteTarget::ToggleProxy,
            ),
            ("palette.proxy", "", PaletteTarget::ToggleSystemProxy),
            ("palette.tun", "", PaletteTarget::ToggleTun),
            ("palette.test", "Ctrl+T", PaletteTarget::TestAll),
            ("palette.fastest", "", PaletteTarget::TestAllBest),
        ]
        .into_iter()
        .filter(move |(key, _, _)| matches_query(key, query))
        .map(|(key, hint, target)| PaletteItem {
            kind: "action",
            label: t(key).to_string(),
            hint: shortcut_label(hint),
            target,
        });
        let nodes = self
            .nodes
            .iter()
            .enumerate()
            .filter(move |(_, node)| query.is_empty() || node.name.to_lowercase().contains(query))
            .map(|(index, node)| PaletteItem {
                kind: "node",
                label: node.name.clone(),
                hint: node
                    .latency_ms
                    .map(|ms| format!("{ms} ms"))
                    .unwrap_or_default(),
                target: PaletteTarget::UseNode(index),
            });
        pages.chain(actions).chain(nodes)
    }

    fn palette_query(&self, cx: &App) -> String {
        self.palette_input.read(cx).value().trim().to_lowercase()
    }

    pub(crate) fn run_palette_first(&mut self, cx: &mut Context<Self>) {
        if !self.palette_open {
            return;
        }
        let query = self.palette_query(cx);
        let item = self.palette_items(&query).nth(self.palette_index);
        if let Some(item) = item {
            self.run_palette_item(item, cx);
        }
    }

    pub(crate) fn palette_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.palette_open {
            return;
        }
        let next = self.palette_index.saturating_add_signed(delta);
        if next < self.palette_index
            || self
                .palette_items(&self.palette_query(cx))
                .nth(next)
                .is_some()
        {
            self.palette_index = next;
            cx.notify();
        }
    }

    pub(crate) fn render_palette(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if !self.palette_open {
            return div().into_any_element();
        }

        let query = self.palette_query(cx);
        let mut start = self.palette_index / PAGE_SIZE * PAGE_SIZE;
        let mut items: Vec<_> = self
            .palette_items(&query)
            .skip(start)
            .take(PAGE_SIZE + 1)
            .collect();
        // A subscription may have disappeared while the palette was open.
        if items.is_empty() && start != 0 {
            start = 0;
            self.palette_index = 0;
            items = self.palette_items(&query).take(PAGE_SIZE + 1).collect();
        }
        let has_more = items.len() > PAGE_SIZE;
        items.truncate(PAGE_SIZE);
        let end = start + items.len();
        self.palette_index = self.palette_index.min(end.saturating_sub(1));

        let mut list = div()
            .id("palette-list")
            .flex()
            .flex_col()
            .py_1()
            .max_h(px(320.0))
            .overflow_y_scroll();
        if items.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_4()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_MUTED()))
                    .child(t("palette.empty")),
            );
        }
        for (i, item) in items.into_iter().enumerate() {
            let (kind, kind_color) = match item.kind {
                "page" => (t("palette.page"), PURPLE()),
                "action" => (t("palette.action"), ACCENT()),
                _ => (t("palette.node"), SUCCESS()),
            };
            let selected = start + i == self.palette_index;
            let row = div()
                .id(SharedString::from(format!("palette-item-{}", i)))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py_1p5()
                .cursor_pointer()
                .when(selected, |d| d.bg(rgba(with_alpha(ACCENT(), 0x1a))))
                .hover(|s| s.bg(rgba(with_alpha(ACCENT(), 0x14))))
                .child(
                    div()
                        .w(px(70.0))
                        .flex_shrink_0()
                        .child(mini_badge(kind, kind_color)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(SMALL))
                        .text_color(rgb(if selected { ACCENT() } else { TEXT_PRIMARY() }))
                        .truncate()
                        .child(item.label.clone()),
                )
                .when(!item.hint.is_empty(), |d| {
                    d.child(
                        div()
                            .text_size(px(TINY))
                            .font_family(MONO_FONT)
                            .text_color(rgb(TEXT_MUTED()))
                            .flex_shrink_0()
                            .child(item.hint.clone()),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_palette_item(item.clone(), cx);
                }));
            list = list.child(row);
        }

        deferred(
            div()
                .id("palette-backdrop")
                .absolute()
                .inset_0()
                .size_full()
                .bg(rgba(0x000000a0))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(96.0))
                .on_click(cx.listener(|this, _, _, cx| this.close_palette(cx)))
                .child(
                    div()
                        .id("palette-panel")
                        .key_context("Palette")
                        .w(px(480.0))
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .bg(rgb(BG_PANEL()))
                        .border_1()
                        .border_color(rgba(with_alpha(ACCENT(), 0x40)))
                        .shadow_lg()
                        .occlude()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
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
                                        .text_size(px(BODY))
                                        .font_family(MONO_FONT)
                                        .text_color(rgb(ACCENT()))
                                        .child(">_"),
                                )
                                .child(Input::new(&self.palette_input).small().w_full()),
                        )
                        .child(list)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_1p5()
                                .border_t_1()
                                .border_color(rgba(with_alpha(BORDER(), 0x99)))
                                .child(
                                    div()
                                        .text_size(px(TINY))
                                        .text_color(rgb(TEXT_MUTED()))
                                        .child(t("palette.help")),
                                )
                                .when(end > 0, |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_size(px(TINY))
                                            .font_family(MONO_FONT)
                                            .text_color(rgb(TEXT_MUTED()))
                                            .when(start > 0, |d| {
                                                d.child(tint_action("palette-prev", "←").on_click(
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.palette_index = start - PAGE_SIZE;
                                                        cx.notify();
                                                    }),
                                                ))
                                            })
                                            .child(format!("{}–{end}", start + 1))
                                            .when(has_more, |d| {
                                                d.child(tint_action("palette-next", "→").on_click(
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.palette_index = end;
                                                        cx.notify();
                                                    }),
                                                ))
                                            }),
                                    )
                                }),
                        ),
                ),
        )
        .with_priority(1)
        .into_any_element()
    }
}
