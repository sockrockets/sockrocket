//! Desktop subscriptions, local node imports, and health checks.

use crate::app::*;
use crate::theme::*;
use crate::views::nodes::confirm_armed;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use sockrocket_gui::desktop_import::{
    Additions, ImportError, Source as ImportSource, prepare, subscription_url,
};
use sockrocket_gui::i18n::t;
use std::sync::atomic::{AtomicU64, Ordering};

/// Two-step confirm state for "Clear Nodes" (same pattern as the Nodes page
/// "Delete All", see views/nodes.rs).
static CLEAR_NODES_ARMED_AT: AtomicU64 = AtomicU64::new(0);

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

/// Form row: SMALL muted label on the left, control on the right.
fn form_row(label: &str, control: impl IntoElement) -> Div {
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
                .child(label.to_string()),
        )
        .child(control)
}

impl AppState {
    fn choose_import_file(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.local_import_pending {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("config.import").into()),
        });
        self.local_import_pending = true;
        cx.notify();
        cx.spawn_in(window, async move |weak, cx| {
            let picked = picker.await;
            weak.update_in(cx, |this, window, cx| {
                this.local_import_pending = false;
                match picked {
                    Ok(Ok(Some(mut files))) => {
                        if let Some(path) = files.pop() {
                            this.import_local(ImportSource::File(path), None, window, cx);
                        }
                    }
                    Ok(Ok(None)) => {} // Cancel keeps the previous status and input.
                    _ => this.import_status = t("config.error.picker").into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn import_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        if let Some(url) = subscription_url(&text) {
            // Provide a review step before contacting the provider. Never
            // replace an unfinished subscription the user has been editing.
            self.config_tab = ConfigTab::ImportSubscription;
            let draft = self.import_url_input.read(cx).value();
            if draft.trim().is_empty()
                || draft.trim() == url
                || self.subscriptions.iter().any(|sub| sub.url == draft.trim())
            {
                self.import_url_input.update(cx, |input, cx| {
                    input.set_masked(true, window, cx);
                    input.set_value(url.to_owned(), window, cx);
                });
                self.import_status = t("config.url_ready").into();
            } else {
                self.import_status = t("config.error.draft").into();
            }
            cx.notify();
            return;
        }
        self.import_local(ImportSource::Text(text), None, window, cx);
    }

    fn add_node_from_uri(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.node_uri_input.read(cx).value();
        self.import_local(ImportSource::Text(text.to_string()), Some(text), window, cx);
    }

    fn import_local(
        &mut self,
        source: ImportSource,
        editor_text: Option<SharedString>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.local_import_pending {
            return;
        }
        if !self.persist_on_exit {
            self.import_status = t("config.error.unavailable").into();
            cx.notify();
            return;
        }
        self.local_import_pending = true;
        self.import_status = t("config.reading").into();
        cx.notify();
        let generation = self.nodes_content_generation;
        let saved = self.nodes.clone();
        let handle = self.tokio_handle.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let result = handle.spawn_blocking(move || prepare(source, &saved)).await;
            weak.update_in(cx, |this, window, cx| {
                this.local_import_pending = false;
                this.import_status = match result {
                    Err(_) => t("config.error.parse").into(),
                    Ok(Err(error)) => t(match error {
                        ImportError::Unreadable => "config.error.read",
                        ImportError::TooLarge => "config.error.size",
                        ImportError::InvalidEncoding => "config.error.encoding",
                        ImportError::Empty => "config.error.empty",
                        ImportError::SubscriptionUrl => "config.error.url",
                        ImportError::NoUsableNodes => "config.error.parse",
                    })
                    .into(),
                    // Never revive nodes cleared while the worker was running,
                    // or apply names/identities from a stale catalog snapshot.
                    Ok(Ok(_)) if generation != this.nodes_content_generation => {
                        t("config.error.changed").into()
                    }
                    Ok(Ok(additions)) => {
                        if additions.skipped == 0
                            && editor_text
                                .is_some_and(|text| this.node_uri_input.read(cx).value() == text)
                        {
                            this.node_uri_input
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        this.append_import(additions, cx)
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn append_import(&mut self, additions: Additions, cx: &mut Context<Self>) -> String {
        let added = additions.nodes.len();
        if added != 0 {
            let _edit = self.begin_live_catalog_edit();
            if self.selected_node.is_none() {
                self.selected_node = Some(self.nodes.len());
            }
            self.nodes.extend(additions.nodes);
            if self.active_proxy_node.is_some() {
                self.refresh_live_catalog(cx);
            }
            self.schedule_persist(cx);
        }
        let icon = if additions.skipped == 0 { "✓" } else { "⚠" };
        format!(
            "{icon} {} {added} · {} {} · {} {}",
            t("config.added"),
            t("config.duplicates"),
            additions.duplicates,
            t("config.skipped"),
            additions.skipped,
        )
    }

    pub(crate) fn render_config(&mut self, cx: &mut Context<Self>) -> Div {
        let mut counts = std::collections::BTreeMap::new();
        for node in &self.nodes {
            let name = protocol_name(&node.protocol);
            *counts.entry(name).or_insert(0usize) += 1;
        }
        let armed = confirm_armed(&CLEAR_NODES_ARMED_AT);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.page_header(t("config.title")))
            .child(self.render_node_import(cx))
            .child(card().child(self.render_subscription_list(cx)))
            .child(
                card()
                    .child(section_label(t("config.summary")))
                    .children(
                        counts
                            .into_iter()
                            .map(|(name, count)| kv_row(name, count.to_string())),
                    )
                    .child(kv_row(t("config.total"), self.nodes.len().to_string()))
                    .when(!self.nodes.is_empty(), |d| {
                        d.child(hairline()).child(
                            div().flex().justify_end().child(
                                Button::new("clear-btn")
                                    .xsmall()
                                    .label(if armed {
                                        t("config.confirm_clear")
                                    } else {
                                        t("config.clear")
                                    })
                                    .tooltip(t("config.confirm_tip"))
                                    .disabled(self.local_import_pending)
                                    .when(armed, |b| b.danger())
                                    .when(!armed, |b| b.ghost())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if confirm_armed(&CLEAR_NODES_ARMED_AT) {
                                            CLEAR_NODES_ARMED_AT.store(0, Ordering::Relaxed);
                                            this.clear_nodes(cx);
                                        } else {
                                            this.arm_destructive_confirm(&CLEAR_NODES_ARMED_AT, cx);
                                        }
                                    })),
                            ),
                        )
                    }),
            )
            .child(self.render_health_check_card(cx))
    }

    fn render_node_import(&self, cx: &mut Context<Self>) -> Div {
        let remote = self.config_tab == ConfigTab::ImportSubscription;
        let fetching = self
            .refreshing_subscriptions
            .contains(self.import_url_input.read(cx).value().trim());
        let pending = self.local_import_pending;
        card()
            .child(section_label(t("config.import")))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_1()
                    .border_b_1()
                    .border_color(rgba(with_alpha(BORDER(), 0x99)))
                    .child(
                        tab_button("config-tab-import", t("config.subscription"), remote).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.config_tab = ConfigTab::ImportSubscription;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        tab_button("config-tab-uri", t("config.text"), !remote).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.config_tab = ConfigTab::AddByUri;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(if remote {
                Input::new(&self.import_url_input)
                    .xsmall()
                    .cleanable(true)
                    .mask_toggle()
            } else {
                Input::new(&self.node_uri_input).xsmall().cleanable(true)
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(if remote {
                        Button::new("import-btn")
                            .xsmall()
                            .label(t("config.fetch"))
                            .primary()
                            .loading(fetching)
                            .disabled(fetching || pending)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_subscription(cx);
                            }))
                    } else {
                        Button::new("add-uri-btn")
                            .xsmall()
                            .label(t("config.add"))
                            .primary()
                            .disabled(pending)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_node_from_uri(window, cx);
                            }))
                    })
                    .child(
                        Button::new("import-file")
                            .xsmall()
                            .label(t("config.file"))
                            .disabled(pending)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_import_file(window, cx);
                            })),
                    )
                    .child(
                        Button::new("import-clipboard")
                            .xsmall()
                            .label(t("config.clipboard"))
                            .disabled(pending)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.import_clipboard(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_MUTED()))
                    .child(t("config.hint")),
            )
            .when(!self.import_status.is_empty(), |d| {
                d.child(alert_strip(
                    alert_kind_for(&self.import_status),
                    self.import_status.clone(),
                ))
            })
    }

    pub(crate) fn render_health_check_card(&mut self, cx: &mut Context<Self>) -> Div {
        let enabled = self.health_check.enabled;
        let auto_switch = self.health_check.auto_switch;
        let interval_label = format!("{}s", self.health_check.interval_secs);
        let threshold_label = format!("{}", self.health_check.failure_threshold);
        let health_status = self.health_status.clone();

        card()
            .child(section_label(t("config.health")))
            .child(form_row(
                t("config.health.enabled"),
                Button::new("hc-toggle")
                    .xsmall()
                    .label(if enabled {
                        t("config.on")
                    } else {
                        t("config.off")
                    })
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_health_check(cx);
                    })),
            ))
            .child(form_row(
                t("config.health.interval"),
                Button::new("hc-interval")
                    .xsmall()
                    .label(interval_label)
                    .tooltip(t("config.health.interval_tip"))
                    .ghost()
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cycle_health_interval(cx);
                    })),
            ))
            .child(form_row(
                t("config.health.threshold"),
                Button::new("hc-threshold")
                    .xsmall()
                    .label(threshold_label)
                    .tooltip(t("config.health.threshold_tip"))
                    .ghost()
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cycle_health_threshold(cx);
                    })),
            ))
            .child(form_row(
                t("config.health.switch"),
                Button::new("hc-auto-switch")
                    .xsmall()
                    .label(if auto_switch {
                        t("config.on")
                    } else {
                        t("config.off")
                    })
                    .ghost()
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_health_auto_switch(cx);
                    })),
            ))
            .child(if !health_status.is_empty() {
                alert_strip(alert_kind_for(&health_status), health_status).into_any_element()
            } else {
                div().into_any_element()
            })
            .child(hairline())
            .child(
                div()
                    .text_size(px(SMALL))
                    .text_color(rgb(TEXT_MUTED()))
                    .child(t("config.health.hint")),
            )
    }
}
