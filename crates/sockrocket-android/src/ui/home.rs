use super::*;

impl MobileApp {
    pub(super) fn primary(&self, cx: &Context<Self>) -> impl IntoElement {
        let s = &self.snap;
        let action = Primary::for_snapshot(s);
        let title = action.label();
        let disabled = action == Primary::Wait;
        let color = if action == Primary::Disconnect {
            0xc52e3d
        } else {
            0x0965d8
        };
        div()
            .flex_shrink_0()
            .px_4()
            .py(px(if self.compact { 5. } else { 12. }))
            .child(
                button("primary", title)
                    .w_full()
                    .h(px(if self.compact { 48. } else { 54. }))
                    .rounded(px(15.))
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xffffff))
                    .bg(rgb(if disabled { 0x697488 } else { color }))
                    .aria_disabled(disabled)
                    .child(title)
                    .when(!disabled, |b| {
                        b.on_click(cx.listener(move |this, _, _, cx| match action {
                            Primary::Import => this.go(Tab::Import, cx),
                            Primary::Select => this.go(Tab::Nodes, cx),
                            Primary::Connect | Primary::Direct | Primary::Retry => {
                                runtime::connect()
                            }
                            Primary::Cancel | Primary::Disconnect => runtime::disconnect(),
                            Primary::Wait => {}
                        }))
                    }),
            )
    }

    pub(super) fn home(&self, cx: &Context<Self>) -> AnyElement {
        let c = self.colors;
        let s = &self.snap;
        let connected = s.state == ConnState::Connected;
        let first = s.nodes.is_empty();
        let direct = s.mode == ProxyMode::Direct;
        let (title, detail, color) = match s.state {
            ConnState::Disconnected if direct => {
                ("未连接", "直连模式下，VPN 不使用代理节点。".into(), c.muted)
            }
            ConnState::Disconnected if first => {
                ("未连接", "先导入订阅或节点，再连接 VPN。".into(), c.muted)
            }
            ConnState::Disconnected if s.selected.is_none() => {
                ("未连接", "请先选择一个可用节点。".into(), c.muted)
            }
            ConnState::Disconnected => ("未连接", "首次连接需要允许系统建立 VPN。".into(), c.muted),
            ConnState::Connecting => ("正在连接", s.status.clone(), c.blue),
            ConnState::Disconnecting => ("正在断开", "正在关闭 VPN…".into(), c.muted),
            ConnState::Error => ("连接失败", s.status.clone(), c.bad),
            ConnState::Connected => match s.check {
                Check::Ok(ms) if direct => ("直连中", format!("直连验证通过 · {ms} ms"), c.good),
                Check::Unreachable if direct => {
                    ("直连未验证", "请检查网络后重新验证。".into(), c.warn)
                }
                Check::Ok(ms) => ("已连接", format!("出口验证通过 · {ms} ms"), c.good),
                Check::Unreachable => (
                    "出口未验证",
                    "VPN 仍在运行，可重试或切换节点。".into(),
                    c.warn,
                ),
                _ if direct => ("直连中", "正在验证直连网络…".into(), c.blue),
                _ => ("VPN 已建立", "正在验证出口连通性…".into(), c.blue),
            },
        };
        let selected = s.selected.and_then(|i| s.nodes.get(i));
        let current = selected
            .map_or(
                if direct {
                    "直连无需节点"
                } else {
                    "未选择节点"
                },
                |n| n.name.as_str(),
            )
            .to_owned();
        let subtitle = selected
            .map(|n| {
                if direct {
                    format!("{} · 直连时不使用此节点", n.protocol.to_ascii_uppercase())
                } else {
                    n.protocol.to_ascii_uppercase()
                }
            })
            .unwrap_or_else(|| {
                if first {
                    "从剪贴板、文件或文本导入".into()
                } else {
                    "点此进入节点列表".into()
                }
            });
        let (hours, minutes, seconds) = (
            s.traffic.elapsed / 3600,
            s.traffic.elapsed / 60 % 60,
            s.traffic.elapsed % 60,
        );
        let status = column()
            .px_4()
            .py(px(if self.compact { 8. } else { 16. }))
            .gap(px(if self.compact { 2. } else { 6. }))
            .child(
                row()
                    .gap(px(9.))
                    .child(div().size(px(10.)).rounded_full().bg(rgb(color)))
                    .child(
                        div()
                            .text_size(px(23.))
                            .font_weight(FontWeight::BOLD)
                            .child(title),
                    )
                    .when(connected, |r| {
                        r.child(div().flex_1()).child(caption(
                            format!("{hours:02}:{minutes:02}:{seconds:02}"),
                            c.muted,
                        ))
                    }),
            )
            .child(
                div()
                    .text_size(px(14.))
                    .text_color(rgb(c.muted))
                    .child(detail),
            );
        let traffic = group(c)
            .p_4()
            .gap_2()
            .child(
                row().gap_2().children(
                    [
                        ("下载", rate(s.traffic.down)),
                        ("上传", rate(s.traffic.up)),
                        ("连接数", s.traffic.active.to_string()),
                    ]
                    .map(|(key, value)| {
                        column()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(caption(key, c.muted))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(value),
                            )
                    }),
                ),
            )
            .child(caption(
                format!(
                    "本次下载 {}  ·  上传 {}",
                    bytes(s.traffic.received),
                    bytes(s.traffic.sent)
                ),
                c.muted,
            ));
        let node = button("current-node", format!("选择节点，当前{current}"))
            .w_full()
            .px_4()
            .py(px(if self.compact { 7. } else { 15. }))
            .gap_3()
            .child(tile(glyph!("nav-nodes", 22., 0xffffff), 0x096ae5))
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(current),
                    )
                    .child(caption(subtitle, c.muted).truncate()),
            )
            .child(glyph!("chevron-right", 18., c.faint))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.go(if first { Tab::Import } else { Tab::Nodes }, cx)
            }));
        let mode = column()
            .p_4()
            .gap_2()
            .child(div().font_weight(FontWeight::MEDIUM).child("分流模式"))
            .child(
                row().p(px(3.)).rounded(px(13.)).bg(rgb(c.canvas)).children(
                    [
                        (ProxyMode::Rule, "规则"),
                        (ProxyMode::Global, "全局"),
                        (ProxyMode::Direct, "直连"),
                    ]
                    .map(|(mode, label)| {
                        let active = s.mode == mode;
                        let disabled = s.busy
                            || matches!(s.state, ConnState::Connecting | ConnState::Disconnecting);
                        button(label, label)
                            .flex_1()
                            .aria_selected(active)
                            .aria_disabled(disabled)
                            .rounded(px(11.))
                            .text_color(rgb(if active { c.blue } else { c.muted }))
                            .when(active, |d| {
                                d.bg(rgb(c.selected)).font_weight(FontWeight::SEMIBOLD)
                            })
                            .child(label)
                            .when(!disabled && !active, |d| {
                                d.on_click(cx.listener(move |_, _, _, _| {
                                    runtime::change(Change::Mode(mode.clone()))
                                }))
                            })
                    }),
                ),
            )
            .child(caption(
                match s.mode {
                    ProxyMode::Rule => "按规则分流，国内地址默认直连。",
                    ProxyMode::Global => "交给 VPN 的流量都通过所选节点。",
                    ProxyMode::Direct => "流量直接访问网络，不经过代理节点。",
                },
                c.muted,
            ));
        let connection = group(c)
            .child(status)
            .child(rule(c).ml_4())
            .child(node)
            .when(connected && s.check == Check::Unreachable, |d| {
                d.child(
                    button("recheck", "重新验证网络")
                        .text_color(rgb(c.blue))
                        .child(if direct {
                            "重新验证网络"
                        } else {
                            "重新验证出口"
                        })
                        .on_click(cx.listener(|_, _, _, _| runtime::retry_verification())),
                )
            });
        scroll("home")
            .child(connection)
            .child(group(c).child(mode))
            .when(connected, |d| d.child(traffic))
            .when(!first && !connected, |d| {
                d.child(
                    group(c).child(
                        button("go-nodes", "管理节点")
                            .px_4()
                            .h(px(56.))
                            .gap_3()
                            .child(glyph!("gallery-vertical-end", 20., c.blue))
                            .child("管理节点")
                            .child(div().flex_1())
                            .child(caption(format!("{} 个节点", s.nodes.len()), c.muted))
                            .child(glyph!("chevron-right", 17., c.faint))
                            .on_click(cx.listener(|this, _, _, cx| this.go(Tab::Nodes, cx))),
                    ),
                )
            })
            .into_any_element()
    }
}
