//! Mobile GPUI screens for connect, nodes, import, and logs.

use gpui::prelude::*;
use gpui::*;
use sockrocket_core::config::model::ProxyMode;

use crate::runtime::{self, ConnState, Snapshot};

pub fn open_main_window(cx: &mut App) {
    let handle = runtime::tokio_handle();
    cx.open_window(WindowOptions::default(), |window, cx| {
        cx.new(|cx| MobileApp::new(window, cx, handle))
    })
    .expect("open Android window");
}

struct MobileApp {
    snapshot: Snapshot,
    tab: Tab,
    import_hint: String,
    tokio: tokio::runtime::Handle,
    _poll: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Nodes,
    Import,
    Logs,
}

impl MobileApp {
    fn new(_window: &mut Window, cx: &mut Context<Self>, tokio: tokio::runtime::Handle) -> Self {
        let snapshot = runtime::current_snapshot();
        let poll = cx.spawn(async move |this, cx| {
            let mut rx = runtime::subscribe();
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                let snap = rx.borrow().clone();
                if this
                    .update(cx, |this, cx| {
                        this.snapshot = snap;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            snapshot,
            tab: Tab::Home,
            import_hint: "复制订阅链接或节点 URI 后点导入".into(),
            tokio,
            _poll: poll,
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let handle = self.tokio.clone();
        cx.spawn(async move |this, cx| {
            let result = handle.spawn(async { runtime::connect().await }).await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Err(error)) = result {
                    this.snapshot.status = format!("{error:#}");
                }
                this.snapshot = runtime::current_snapshot();
                cx.notify();
            });
        })
        .detach();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        let handle = self.tokio.clone();
        cx.spawn(async move |this, cx| {
            let _ = handle.spawn(async { runtime::disconnect().await }).await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = runtime::current_snapshot();
                cx.notify();
            });
        })
        .detach();
    }

    fn import_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            self.import_hint = "剪贴板是空的".into();
            cx.notify();
            return;
        };
        let Some(text) = item.text() else {
            self.import_hint = "剪贴板没有文本".into();
            cx.notify();
            return;
        };
        let text = text.trim().to_string();
        if text.starts_with("http://") || text.starts_with("https://") {
            let handle = self.tokio.clone();
            cx.spawn(async move |this, cx| {
                let result = handle
                    .spawn({
                        let text = text.clone();
                        async move { runtime::import_subscription(&text).await }
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.import_hint = match result {
                        Ok(Ok(count)) => format!("已导入 {count} 个节点"),
                        Ok(Err(error)) => format!("{error:#}"),
                        Err(error) => format!("{error}"),
                    };
                    this.snapshot = runtime::current_snapshot();
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        match runtime::import_text(&text) {
            Ok(count) => self.import_hint = format!("已导入 {count} 个节点"),
            Err(error) => self.import_hint = format!("{error:#}"),
        }
        self.snapshot = runtime::current_snapshot();
        cx.notify();
    }
}

impl Render for MobileApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let insets = window.insets().effective();
        let connected = self.snapshot.state == ConnState::Connected;
        let connecting = self.snapshot.state == ConnState::Connecting;
        let selected_name = self
            .snapshot
            .selected
            .and_then(|index| self.snapshot.nodes.get(index))
            .map(|node| node.name.clone())
            .unwrap_or_else(|| "未选择节点".into());

        div()
            .size_full()
            .bg(rgb(0x10141c))
            .text_color(rgb(0xe8edf5))
            .pt(insets.top)
            .pb(insets.bottom)
            .pl(insets.left)
            .pr(insets.right)
            .flex()
            .flex_col()
            .child(
                div()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xl().child("Sockrocket"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x9aa6b8))
                            .child(self.snapshot.status.clone()),
                    ),
            )
            .child(div().flex_1().overflow_hidden().child(match self.tab {
                Tab::Home => self.home_view(connected, connecting, selected_name, cx),
                Tab::Nodes => self.nodes_view(cx),
                Tab::Import => self.import_view(cx),
                Tab::Logs => self.logs_view(),
            }))
            .child(self.tab_bar(cx))
    }
}

impl MobileApp {
    fn home_view(
        &self,
        connected: bool,
        connecting: bool,
        selected_name: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mode_label = match self.snapshot.mode {
            ProxyMode::Global => "全局",
            ProxyMode::Rule => "规则",
            ProxyMode::Direct => "直连",
        };
        div()
            .id("home")
            .size_full()
            .px_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(card("当前节点", selected_name))
            .child(card("分流模式", mode_label.to_string()))
            .child(
                div()
                    .id("toggle")
                    .mt_4()
                    .h(px(52.))
                    .rounded_lg()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if connected {
                        rgb(0xb42318)
                    } else {
                        rgb(0x1570ef)
                    })
                    .child(if connecting {
                        "处理中…"
                    } else if connected {
                        "断开"
                    } else {
                        "连接"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if connecting {
                            return;
                        }
                        if connected {
                            this.disconnect(cx);
                        } else {
                            this.connect(cx);
                        }
                    })),
            )
            .child(
                div()
                    .id("cycle-mode")
                    .h(px(44.))
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(0x2b3545))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child("切换分流模式")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = match this.snapshot.mode {
                            ProxyMode::Rule => ProxyMode::Global,
                            ProxyMode::Global => ProxyMode::Direct,
                            ProxyMode::Direct => ProxyMode::Rule,
                        };
                        let _ = runtime::set_mode(next);
                        this.snapshot = runtime::current_snapshot();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn nodes_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.snapshot.selected;
        let mut list = div()
            .id("nodes")
            .size_full()
            .px_4()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2();
        if self.snapshot.nodes.is_empty() {
            list = list.child(
                div()
                    .text_color(rgb(0x9aa6b8))
                    .child("还没有节点，先到导入页粘贴订阅或 URI。"),
            );
        }
        for (index, node) in self.snapshot.nodes.iter().enumerate() {
            let active = selected == Some(index);
            list = list.child(
                div()
                    .id(("node", index))
                    .p_3()
                    .rounded_lg()
                    .bg(if active { rgb(0x1d4e89) } else { rgb(0x1a2130) })
                    .child(node.name.clone())
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x9aa6b8))
                            .child(format!("{}:{}", node.server, node.port)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let _ = runtime::select_node(index);
                        this.snapshot = runtime::current_snapshot();
                        cx.notify();
                    })),
            );
        }
        list.into_any_element()
    }

    fn import_view(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("import")
            .size_full()
            .px_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_color(rgb(0x9aa6b8))
                    .child(self.import_hint.clone()),
            )
            .child(
                div()
                    .id("paste")
                    .h(px(48.))
                    .rounded_lg()
                    .bg(rgb(0x1570ef))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child("从剪贴板导入")
                    .on_click(cx.listener(|this, _, _, cx| this.import_clipboard(cx))),
            )
            .into_any_element()
    }

    fn logs_view(&self) -> AnyElement {
        div()
            .id("logs")
            .size_full()
            .px_4()
            .overflow_y_scroll()
            .child(self.snapshot.log.clone())
            .into_any_element()
    }

    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .border_t_1()
            .border_color(rgb(0x2b3545))
            .children([
                tab_button("首页", Tab::Home, self.tab, cx),
                tab_button("节点", Tab::Nodes, self.tab, cx),
                tab_button("导入", Tab::Import, self.tab, cx),
                tab_button("日志", Tab::Logs, self.tab, cx),
            ])
    }
}

fn tab_button(
    label: &'static str,
    tab: Tab,
    current: Tab,
    cx: &mut Context<MobileApp>,
) -> AnyElement {
    div()
        .id(label)
        .flex_1()
        .h(px(52.))
        .flex()
        .items_center()
        .justify_center()
        .text_color(if current == tab {
            rgb(0x7cb7ff)
        } else {
            rgb(0x9aa6b8)
        })
        .child(label)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.tab = tab;
            cx.notify();
        }))
        .into_any_element()
}

fn card(title: &'static str, value: String) -> impl IntoElement {
    div()
        .p_3()
        .rounded_lg()
        .bg(rgb(0x1a2130))
        .child(div().text_sm().text_color(rgb(0x9aa6b8)).child(title))
        .child(div().child(value))
}
