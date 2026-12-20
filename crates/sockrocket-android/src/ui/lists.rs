use super::*;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

impl MobileApp {
    pub(super) fn nodes(&self, cx: &Context<Self>) -> AnyElement {
        let s = &self.snap;
        let c = self.colors;
        if s.nodes.is_empty() {
            return scroll("empty-nodes")
                .child(
                    group(c)
                        .p_4()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("还没有节点"),
                        )
                        .child(caption(
                            "可以从剪贴板导入订阅，也可以选择本地配置文件。",
                            c.muted,
                        ))
                        .child(
                            button("first-node", "导入节点")
                                .rounded(px(12.))
                                .bg(rgb(c.blue))
                                .text_color(rgb(c.surface))
                                .child("导入节点")
                                .on_click(cx.listener(|this, _, _, cx| this.go(Tab::Import, cx))),
                        ),
                )
                .into_any_element();
        }
        let search = if s.search.is_empty() {
            "搜索节点或协议".into()
        } else {
            s.search.clone()
        };
        let sort = if self.fastest {
            "延迟优先"
        } else {
            "原始顺序"
        };
        let controls = row()
            .flex_shrink_0()
            .gap_1()
            .child(
                row()
                    .flex_1()
                    .min_w_0()
                    .rounded(px(13.))
                    .bg(rgb(c.surface))
                    .child(
                        button("search", search.clone())
                            .flex_1()
                            .min_w_0()
                            .justify_start()
                            .pl_3()
                            .gap_2()
                            .child(glyph!("search", 18., c.muted))
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_color(rgb(if s.search.is_empty() {
                                        c.muted
                                    } else {
                                        c.text
                                    }))
                                    .child(search),
                            )
                            .on_click(cx.listener(|this, _, _, _| {
                                if vpn::request_search(&this.snap.search).is_err() {
                                    runtime::message("暂时无法打开搜索，请重试");
                                }
                            })),
                    )
                    .when(!s.search.is_empty(), |d| {
                        d.child(
                            button("clear-search", "清空搜索")
                                .w(px(48.))
                                .child(glyph!("circle-x", 18., c.muted))
                                .on_click(
                                    cx.listener(|_, _, _, _| runtime::set_search(String::new())),
                                ),
                        )
                    }),
            )
            .child(
                button("sort", "切换排序方式")
                    .px_2()
                    .text_size(px(14.))
                    .text_color(rgb(c.blue))
                    .child(sort)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fastest = !this.fastest;
                        this.visible = this.snap.filtered_indices(this.fastest);
                        this.list_id = this.list_id.wrapping_add(1);
                        cx.notify();
                    })),
            )
            .when(self.compact, |d| {
                let label = if s.probing { "停止" } else { "测速" };
                d.child(
                    button(
                        "test-compact",
                        if s.probing {
                            "停止测速"
                        } else {
                            "全部测速"
                        },
                    )
                    .text_color(rgb(c.blue))
                    .w(px(48.))
                    .child(label)
                    .on_click(cx.listener(|_, _, _, _| runtime::toggle_probe())),
                )
            });
        let list = uniform_list(
            ("node-list", self.list_id),
            self.visible.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|i| {
                        this.visible
                            .get(i)
                            .copied()
                            .map(|index| this.node_row(index, cx))
                    })
                    .collect()
            }),
        )
        .size_full();
        column()
            .size_full()
            .px_4()
            .pt_1()
            .pb_2()
            .gap_2()
            .child(controls)
            .when(self.visible.is_empty(), |d| {
                d.child(
                    group(c).p_4().gap_1().child("没有匹配的节点").child(
                        button("reset", "显示全部节点")
                            .text_color(rgb(c.blue))
                            .child("显示全部节点")
                            .on_click(cx.listener(|_, _, _, _| runtime::set_search(String::new()))),
                    ),
                )
            })
            .when(!self.visible.is_empty(), |d| {
                d.child(group(c).flex_1().min_h_0().child(list))
            })
            .into_any_element()
    }

    fn node_row(&self, i: usize, cx: &Context<Self>) -> AnyElement {
        let c = self.colors;
        let s = &self.snap;
        let row_data = &s.nodes[i];
        let selected = s.selected == Some(i);
        let rev = s.revision;
        let (latency, color) = match s.latencies[i] {
            Check::Ok(ms) => (format!("{ms} ms"), c.good),
            Check::Unreachable => ("失败".to_owned(), c.warn),
            _ if s.probing => ("等待".to_owned(), c.muted),
            _ => (String::new(), c.muted),
        };
        let locked = s.busy || matches!(s.state, ConnState::Connecting | ConnState::Disconnecting);
        let live = selected && s.state == ConnState::Connected && s.mode != ProxyMode::Direct;
        let title = if live {
            "使用中"
        } else if selected {
            "已选择"
        } else {
            ""
        };
        let desc = format!(
            "{} · {}{}",
            row_data.protocol.to_ascii_uppercase(),
            title,
            latency
        );
        let sub = if selected {
            format!("{}  ·  {title}", row_data.protocol.to_ascii_uppercase())
        } else {
            row_data.protocol.to_ascii_uppercase()
        };
        row()
            .h(px(if self.compact { 62. } else { 72. }))
            .w_full()
            .border_b_1()
            .border_color(rgb(c.line))
            .when(selected, |d| d.bg(rgb(c.tint)))
            .child(
                button(("select", i), format!("{} {desc}", row_data.name))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl_3()
                    .gap_2()
                    .aria_selected(selected)
                    .aria_disabled(locked)
                    .child(if selected {
                        glyph!("circle-check", 20., c.blue)
                    } else {
                        glyph!("circle", 20., c.faint)
                    })
                    .child(
                        column()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(15.))
                                    .child(row_data.name.clone()),
                            )
                            .child(
                                caption(sub, if selected { c.blue } else { c.muted }).truncate(),
                            ),
                    )
                    .child(caption(latency, color))
                    .when(!locked, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.go(Tab::Home, cx);
                            if !selected {
                                runtime::change(Change::Select(i, rev));
                            }
                        }))
                    }),
            )
            .child(
                button(("del", i), format!("移除 {}", row_data.name))
                    .w(px(48.))
                    .aria_disabled(locked)
                    .child(glyph!("trash-2", 17., c.faint))
                    .when(!locked, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.removal = Some(Removal::Node(i));
                            cx.notify();
                        }))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn import(&self, cx: &Context<Self>) -> AnyElement {
        let c = self.colors;
        let s = &self.snap;
        if let Some(preview) = &s.confirm_url {
            return scroll("review")
                .child(
                    group(c)
                        .p_4()
                        .gap_3()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(18.))
                                .child("添加订阅？"),
                        )
                        .child(div().text_color(rgb(c.blue)).child(preview.host.clone()))
                        .child(if preview.secure {
                            "确认后将通过 HTTPS 获取订阅并保存可用节点。"
                        } else {
                            "确认后将通过 HTTP 获取订阅并保存可用节点。"
                        })
                        .when(!preview.secure, |d| {
                            d.child(caption("此链接未加密，传输中可能暴露订阅内容。", c.warn))
                        })
                        .child(
                            button("confirm-url", "确认导入")
                                .rounded(px(12.))
                                .bg(rgb(0x0965d8))
                                .text_color(rgb(0xffffff))
                                .child("确认导入")
                                .on_click(
                                    cx.listener(|_, _, _, _| runtime::confirm_subscription(true)),
                                ),
                        )
                        .child(
                            button("cancel-url", "取消")
                                .text_color(rgb(c.blue))
                                .child("取消")
                                .on_click(
                                    cx.listener(|_, _, _, _| runtime::confirm_subscription(false)),
                                ),
                        ),
                )
                .into_any_element();
        }
        let mut options = group(c);
        for (i, (title, hint, icon, fill)) in [
            (
                "从剪贴板导入",
                "订阅地址或多条节点链接",
                glyph!("clipboard", 20., 0xffffff),
                0x096ae5,
            ),
            (
                "选择文件",
                "UTF-8 配置文件，最多 8 MiB",
                glyph!("gallery-vertical-end", 20., 0xffffff),
                0x327f76,
            ),
            (
                "手动输入",
                "输入订阅地址或粘贴配置",
                glyph!("edit", 20., 0xffffff),
                0x7260ce,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if i != 0 {
                options = options.child(rule(c).ml_4());
            }
            options = options.child(
                button(("import", i), title)
                    .aria_disabled(s.busy)
                    .px_4()
                    .py(px(15.))
                    .gap_3()
                    .child(tile(icon, fill))
                    .child(
                        column()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(title)
                            .child(caption(hint, c.muted)),
                    )
                    .child(glyph!("chevron-right", 17., c.faint))
                    .when(!s.busy, |b| {
                        b.on_click(cx.listener(move |_, _, _, _| {
                            let result = match i {
                                0 => vpn::read_clipboard()
                                    .map(|text| runtime::deliver_import_file(Ok(text))),
                                1 => vpn::request_import_file(),
                                _ => vpn::request_import_text(),
                            };
                            if result.is_err() {
                                runtime::message(match i {
                                    0 => "未读取到可用文本，请重新复制或手动输入",
                                    1 => "无法打开文件选择器，请重试",
                                    _ => "暂时无法输入，请重试",
                                });
                            }
                        }))
                    }),
            );
        }
        let mut content = scroll("import").child(options).child(
            caption(
                "重复节点会自动跳过。配置文件只导入节点，保留当前分流设置。",
                c.muted,
            )
            .px_1(),
        );
        if !s.nodes.is_empty() {
            content = content.child(
                button("choose", "前往节点列表")
                    .rounded(px(13.))
                    .bg(rgb(c.tint))
                    .text_color(rgb(c.blue))
                    .child(format!("查看 {} 个节点", s.nodes.len()))
                    .on_click(cx.listener(|this, _, _, cx| this.go(Tab::Nodes, cx))),
            );
        }
        if !s.sources.is_empty() {
            let mut group = group(c);
            let rev = s.revision;
            for (i, source) in s.sources.iter().enumerate() {
                if i > 0 {
                    group = group.child(rule(c).ml_4());
                }
                let label = source.label.clone();
                group = group.child(
                    row()
                        .px_3()
                        .py_3()
                        .gap_1()
                        .child(
                            column()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().line_clamp(2).child(label.clone()))
                                .child(caption(last_updated(source.updated), c.muted)),
                        )
                        .child(
                            button(("refresh", i), format!("更新{label}"))
                                .aria_disabled(s.busy)
                                .w(px(52.))
                                .text_color(rgb(c.blue))
                                .child("更新")
                                .when(!s.busy, |b| {
                                    b.on_click(cx.listener(move |_, _, _, _| {
                                        runtime::change(Change::Refresh(i, rev))
                                    }))
                                }),
                        )
                        .child(
                            button(("forget", i), format!("移除{label}"))
                                .aria_disabled(s.busy)
                                .w(px(48.))
                                .child(glyph!("trash-2", 18., c.muted))
                                .when(!s.busy, |b| {
                                    b.on_click(cx.listener(move |this, _, _, cx| {
                                        this.removal = Some(Removal::Source(i));
                                        cx.notify();
                                    }))
                                }),
                        ),
                );
            }
            content = content
                .child(caption("我的订阅", c.muted).px_1())
                .child(group);
        }
        content.into_any_element()
    }

    pub(super) fn logs(&self) -> AnyElement {
        let c = self.colors;
        scroll("logs")
            .child(caption("按时间倒序排列，时间从本次启动开始计算。", c.muted))
            .child(
                group(c)
                    .px_4()
                    .when(self.snap.log.is_empty(), |d| {
                        d.child(caption("连接或导入后，事件会显示在这里。", c.muted).py_4())
                    })
                    .children(self.snap.log.iter().rev().map(|line| {
                        div()
                            .border_b_1()
                            .border_color(rgb(c.line))
                            .py_3()
                            .text_size(px(14.))
                            .child(line.clone())
                    })),
            )
            .child(caption(
                concat!("Sockrocket  ", env!("CARGO_PKG_VERSION")),
                c.muted,
            ))
            .into_any_element()
    }
}

fn last_updated(time: Option<u64>) -> String {
    let Some(ts) = time else {
        return "尚未更新".into();
    };
    let age = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(ts);
    match age {
        0..60 => "刚刚更新".into(),
        60..3600 => format!("{} 分钟前更新", age / 60),
        3600..86400 => format!("{} 小时前更新", age / 3600),
        _ => format!("{} 天前更新", age / 86400),
    }
}
