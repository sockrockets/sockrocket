//! Phone layout. The primary action and navigation stay within reach while
//! content scrolls independently in portrait, landscape and split screen.
use gpui::prelude::*;
use gpui::*;
use sockrocket_core::ProxyMode;

use crate::presentation::{Primary, bytes, rate};
use crate::runtime::{self, Change, Check, ConnState, Snapshot};
use crate::vpn;

macro_rules! glyph {
    ($name:literal, $size:expr, $color:expr) => {
        svg()
            .data(include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../sockrocket-gui/assets/icons/",
                $name,
                ".svg"
            )))
            .size(px($size))
            .flex_shrink_0()
            .text_color(rgb($color))
    };
}

mod home;
mod lists;

#[derive(Clone, Copy)]
struct Palette {
    canvas: u32,
    surface: u32,
    text: u32,
    muted: u32,
    faint: u32,
    line: u32,
    blue: u32,
    tint: u32,
    good: u32,
    bad: u32,
    warn: u32,
    selected: u32,
}

const LIGHT: Palette = Palette {
    canvas: 0xf3f4f8,
    surface: 0xffffff,
    text: 0x151922,
    muted: 0x5e6674,
    faint: 0x838b99,
    line: 0xdfe3ea,
    blue: 0x0965d8,
    tint: 0xe6f0ff,
    good: 0x097a52,
    bad: 0xc22d36,
    warn: 0x9f5100,
    selected: 0xffffff,
};
const DARK: Palette = Palette {
    canvas: 0x101115,
    surface: 0x1c1e25,
    text: 0xf0f2f6,
    muted: 0xb2b8c5,
    faint: 0x9198a7,
    line: 0x353944,
    blue: 0x72b1ff,
    tint: 0x1b324e,
    good: 0x50d8a2,
    bad: 0xff8086,
    warn: 0xffbd67,
    selected: 0x393e49,
};

pub fn open_main_window(cx: &mut App) {
    cx.open_window(WindowOptions::default(), |window, cx| {
        cx.new(|cx| MobileApp::new(window, cx))
    })
    .expect("open Android window");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Nodes,
    Import,
    Logs,
}
impl Tab {
    fn label(self) -> &'static str {
        match self {
            Self::Home => "首页",
            Self::Nodes => "节点",
            Self::Import => "导入",
            Self::Logs => "日志",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    Node(usize),
    Source(usize),
    Log,
}

struct MobileApp {
    focus: FocusHandle,
    snap: Snapshot,
    tab: Tab,
    colors: Palette,
    compact: bool,
    removal: Option<Removal>,
    fastest: bool,
    visible: Vec<usize>,
    list_id: usize,
    _poll: Task<()>,
}

impl MobileApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut rx = runtime::subscribe();
        let snap = rx.borrow_and_update().clone();
        let visible = snap.filtered_indices(false);
        let poll = cx.spawn(async move |this, cx| {
            while rx.changed().await.is_ok() {
                let next = rx.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        let catalog_changed = this.snap.revision != next.revision;
                        let reset = catalog_changed || this.snap.search != next.search;
                        // Keep touch targets still until a running batch completes.
                        let reorder = this.fastest && this.snap.probing && !next.probing;
                        if reset || reorder {
                            this.visible = next.filtered_indices(this.fastest);
                            this.list_id = this.list_id.wrapping_add(1);
                        }
                        if catalog_changed || next.confirm_url.is_some() {
                            this.removal = None;
                        }
                        if next.confirm_url.is_some() {
                            this.tab = Tab::Import;
                        } else if this.tab == Tab::Import
                            && this.snap.nodes.is_empty()
                            && !next.nodes.is_empty()
                        {
                            this.tab = Tab::Home;
                        }
                        this.snap = next;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            focus,
            tab: if snap.confirm_url.is_some() {
                Tab::Import
            } else {
                Tab::Home
            },
            snap,
            colors: LIGHT,
            compact: false,
            removal: None,
            fastest: false,
            visible,
            list_id: 0,
            _poll: poll,
        }
    }

    fn go(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.removal = None;
        if tab != Tab::Import && self.snap.confirm_url.is_some() {
            runtime::confirm_subscription(false);
        }
        if !self.snap.busy && !self.snap.notice.is_empty() {
            runtime::message("");
        }
        cx.notify();
    }

    fn back(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        if self.removal.take().is_some() {
            cx.notify();
        } else if self.snap.confirm_url.is_some() {
            runtime::confirm_subscription(false);
        } else if self.tab == Tab::Nodes && !self.snap.search.is_empty() {
            runtime::set_search(String::new());
        } else if self.tab != Tab::Home {
            self.go(Tab::Home, cx);
        } else {
            // On the home page the system handles Back as usual.
            return;
        }
        cx.stop_propagation();
    }

    fn nav(&self, cx: &Context<Self>) -> impl IntoElement {
        let c = self.colors;
        div()
            .flex()
            .flex_shrink_0()
            .h(px(if self.compact { 48. } else { 64. }))
            .bg(rgb(c.surface))
            .border_t_1()
            .border_color(rgb(c.line))
            .children([Tab::Home, Tab::Nodes, Tab::Import, Tab::Logs].map(|tab| {
                let current = tab == self.tab;
                let color = if current { c.blue } else { c.muted };
                let icon = match tab {
                    Tab::Home => glyph!("nav-dashboard", 22., color),
                    Tab::Nodes => glyph!("nav-nodes", 22., color),
                    Tab::Import => glyph!("plus", 24., color),
                    Tab::Logs => glyph!("nav-logs", 22., color),
                };
                button(tab.label(), tab.label())
                    .flex_1()
                    .h_full()
                    .when(!self.compact, |b| b.flex_col())
                    .gap(px(if self.compact { 6. } else { 3. }))
                    .aria_selected(current)
                    .text_color(rgb(color))
                    .text_size(px(12.))
                    .child(icon)
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| this.go(tab, cx)))
            }))
    }

    fn header(&self, cx: &Context<Self>) -> impl IntoElement {
        let c = self.colors;
        let mut header = row()
            .flex_shrink_0()
            .h(px(if self.compact { 48. } else { 60. }))
            .px(px(18.))
            .gap(px(10.));
        if self.tab == Tab::Home {
            header = header
                .child(tile(glyph!("sockrocket", 25., 0xffffff), 0x096ae5))
                .child(
                    div()
                        .text_size(px(21.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Sockrocket"),
                )
                .child(div().flex_1())
                .child(
                    button("add", "导入节点或订阅")
                        .size(px(48.))
                        .child(glyph!("plus", 26., c.blue))
                        .on_click(cx.listener(|this, _, _, cx| this.go(Tab::Import, cx))),
                );
        } else {
            header = header.child(
                div()
                    .text_size(px(25.))
                    .font_weight(FontWeight::BOLD)
                    .child(self.tab.label()),
            );
            if self.tab == Tab::Nodes {
                header = header.child(caption(self.snap.nodes.len().to_string(), c.muted));
            }
            header = header.child(div().flex_1());
            match self.tab {
                Tab::Nodes if !self.snap.nodes.is_empty() => {
                    let label = if self.snap.probing {
                        format!("停止 {}/{}", self.snap.completed, self.snap.nodes.len())
                    } else {
                        "全部测速".into()
                    };
                    header = header.child(
                        button("test-all", label.clone())
                            .text_color(rgb(c.blue))
                            .px_1()
                            .gap_1()
                            .child(glyph!("bolt", 17., c.blue))
                            .child(label)
                            .on_click(cx.listener(|_, _, _, _| runtime::toggle_probe())),
                    );
                }
                Tab::Logs if !self.snap.log.is_empty() => {
                    header = header.child(
                        button("clear-log", "清空日志")
                            .text_color(rgb(c.blue))
                            .px_2()
                            .child("清空")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.removal = Some(Removal::Log);
                                cx.notify();
                            })),
                    );
                }
                _ => {}
            }
        }
        header
    }

    fn notice(&self, cx: &Context<Self>) -> AnyElement {
        let c = self.colors;
        if let Some(removal) = self.removal {
            let question = match removal {
                Removal::Node(i) => format!(
                    "移除节点「{}」？",
                    self.snap
                        .nodes
                        .get(i)
                        .map(|n| n.name.as_str())
                        .unwrap_or("")
                ),
                Removal::Source(i) => format!(
                    "移除「{}」？已导入的节点会保留。",
                    self.snap
                        .sources
                        .get(i)
                        .map(|s| s.label.as_str())
                        .unwrap_or("此订阅")
                ),
                Removal::Log => "清空此次运行的日志？".into(),
            };
            let rev = self.snap.revision;
            return column()
                .flex_shrink_0()
                .px_4()
                .when(!self.compact, |d| d.pt_3())
                .when(self.compact, |d| d.flex_row().items_center().gap_2())
                .bg(rgb(c.surface))
                .border_t_1()
                .border_color(rgb(c.line))
                .child(
                    div()
                        .when(self.compact, |d| d.flex_1().min_w_0().text_size(px(13.)))
                        .line_clamp(2)
                        .child(question),
                )
                .child(
                    row()
                        .when(self.compact, |d| d.w(px(112.)).flex_shrink_0())
                        .child(
                            button("keep", "取消")
                                .flex_1()
                                .text_color(rgb(c.blue))
                                .child("取消")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.removal = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            button("remove", "确认移除")
                                .flex_1()
                                .text_color(rgb(c.bad))
                                .child("确认")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.removal = None;
                                    match removal {
                                        Removal::Node(i) => runtime::change(Change::Remove(i, rev)),
                                        Removal::Source(i) => {
                                            runtime::change(Change::RemoveSource(i, rev))
                                        }
                                        Removal::Log => runtime::clear_log(),
                                    }
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element();
        }
        let busy = self.snap.busy;
        row()
            .flex_shrink_0()
            .bg(rgb(c.tint))
            .min_h(px(48.))
            .pl_4()
            .gap_2()
            .child(glyph!("info", 17., c.blue))
            .child(
                div()
                    .flex_1()
                    .when(!self.compact, |d| d.py_2())
                    .text_size(px(13.))
                    .child(self.snap.notice.clone()),
            )
            .when(!busy, |d| {
                d.child(
                    button("dismiss", "关闭提示")
                        .w(px(48.))
                        .child(glyph!("x", 18., c.muted))
                        .on_click(cx.listener(|_, _, _, _| runtime::message(""))),
                )
            })
            .into_any_element()
    }
}

impl Render for MobileApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let insets = window.insets().effective();
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let c = if dark { DARK } else { LIGHT };
        self.colors = c;
        gpui_mobile::set_system_chrome(&gpui_mobile::SystemChromeStyle {
            status_bar_color: Some(c.canvas),
            navigation_bar_color: Some(c.surface),
            status_bar_style: if dark {
                gpui_mobile::StatusBarContentStyle::Light
            } else {
                gpui_mobile::StatusBarContentStyle::Dark
            },
        });
        let height = window.viewport_size().height - insets.top - insets.bottom;
        self.compact = height < px(420.);
        let show_header = match self.tab {
            Tab::Home => height >= px(530.),
            Tab::Nodes | Tab::Import => !self.compact,
            Tab::Logs => true,
        };
        column()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::back))
            .size_full()
            .bg(rgb(c.canvas))
            .text_color(rgb(c.text))
            .text_size(px(15.))
            .pt(insets.top)
            .pl(insets.left)
            .pr(insets.right)
            .items_center()
            .child(
                column()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .max_w(px(660.))
                    .when(show_header, |d| d.child(self.header(cx)))
                    .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(
                        match self.tab {
                            Tab::Home => self.home(cx),
                            Tab::Nodes => self.nodes(cx),
                            Tab::Import => self.import(cx),
                            Tab::Logs => self.logs(),
                        },
                    ))
                    .when(
                        self.removal.is_some() || !self.snap.notice.is_empty(),
                        |d| d.child(self.notice(cx)),
                    )
                    .when(self.tab == Tab::Home, |d| d.child(self.primary(cx)))
                    .child(self.nav(cx)),
            )
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(insets.bottom)
                    .bg(rgb(c.surface)),
            )
    }
}

fn row() -> Div {
    div().flex().flex_row().items_center()
}
fn column() -> Div {
    div().flex().flex_col()
}
fn group(c: Palette) -> Div {
    column()
        .flex_shrink_0()
        .rounded(px(16.))
        .overflow_hidden()
        .bg(rgb(c.surface))
}
fn tile(icon: Svg, color: u32) -> Div {
    row()
        .size(px(34.))
        .justify_center()
        .flex_shrink_0()
        .rounded(px(10.))
        .bg(rgb(color))
        .child(icon)
}
fn caption(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .text_size(px(13.))
        .text_color(rgb(color))
        .child(text.into())
}
fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    row()
        .id(id)
        .min_h(px(48.))
        .flex_shrink_0()
        .justify_center()
        .font_weight(FontWeight::MEDIUM)
        .role(Role::Button)
        .aria_label(label)
        .active(|s| s.opacity(0.60))
}
fn scroll(id: &'static str) -> Stateful<Div> {
    column()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .px(px(16.))
        .pt_2()
        .pb_4()
        .gap(px(14.))
}
fn rule(c: Palette) -> Div {
    div().h(px(1.)).flex_shrink_0().bg(rgb(c.line))
}
