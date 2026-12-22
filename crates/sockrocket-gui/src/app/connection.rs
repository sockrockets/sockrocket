//! Lifecycle of the desktop listeners and system proxy. Network validation is
//! tied to the current outbound, which can change without replacing listeners.
use super::*;
use sockrocket_gui::desktop_connection::{ProxyChanges, verify};
use std::sync::LazyLock;

static SYSTEM_PROXY: LazyLock<ProxyChanges> = LazyLock::new(ProxyChanges::default);

pub(crate) fn finish_system_proxy_changes() {
    SYSTEM_PROXY.finish();
}

impl AppState {
    pub(super) fn read_initial_proxy_status(&self, cx: &mut Context<Self>) {
        let request = SYSTEM_PROXY.request();
        let status = self.tokio_handle.spawn_blocking(current_system_proxy_state);
        cx.spawn(async move |weak, cx| {
            if let Ok((enabled, status)) = status.await {
                weak.update(cx, |this, cx| {
                    if SYSTEM_PROXY.current(request) {
                        this.system_proxy_enabled = enabled;
                        this.system_proxy_status = status;
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    pub(crate) fn set_auto_system_proxy(&mut self, on: bool, cx: &mut Context<Self>) {
        self.auto_system_proxy = on;
        self.reconcile_system_proxy(cx);
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(crate) fn set_resume_on_launch(&mut self, on: bool, cx: &mut Context<Self>) {
        self.resume_on_launch = on;
        self.schedule_persist(cx);
        cx.notify();
    }

    pub(super) fn reconcile_system_proxy(&mut self, cx: &mut Context<Self>) {
        let endpoint = self
            .live_listeners
            .filter(|_| self.auto_system_proxy && self.proxy_verified)
            .map(Listeners::http);
        if endpoint.is_none()
            && !self.system_proxy_managed_by_app
            && !self.system_proxy_pending
            && !proxy_journal_path().is_some_and(|path| path.exists())
        {
            return;
        }
        let request = SYSTEM_PROXY.request();
        let handle = self.tokio_handle.clone();
        self.system_proxy_pending = true;
        cx.spawn(async move |weak, cx| {
            let work = handle
                .spawn_blocking(move || {
                    SYSTEM_PROXY.run(request, || {
                        let result = match endpoint {
                            Some(addr) => set_os_proxy(&addr.ip().to_string(), addr.port()),
                            None => clear_os_proxy(),
                        };
                        (result, current_system_proxy_state())
                    })
                })
                .await;
            weak.update(cx, |this, cx| {
                if !SYSTEM_PROXY.current(request) {
                    return;
                }
                this.system_proxy_pending = false;
                match work {
                    Ok(Some((result, (enabled, status)))) => {
                        this.system_proxy_enabled = enabled;
                        this.system_proxy_status = match result {
                            Ok(()) => {
                                this.system_proxy_managed_by_app = endpoint.is_some();
                                status
                            }
                            Err(error) => {
                                // Preserve ownership after a failed restore for later retries.
                                format!("Error: {error:#} · {status}")
                            }
                        };
                    }
                    Err(_) => {
                        this.system_proxy_status = "Error: system proxy worker stopped".into()
                    }
                    Ok(None) => return,
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn cancel_validation(&mut self) {
        self.validation_revision = self.validation_revision.wrapping_add(1);
        self.proxy_verified = false;
        self.proxy_verifying = false;
        if let Some(task) = self.validation_task.take() {
            task.abort();
        }
    }

    pub(crate) fn retry_validation(&mut self, cx: &mut Context<Self>) {
        let Some(listeners) = self.live_listeners else {
            return;
        };
        self.cancel_validation();
        self.proxy_verifying = true;
        if self.system_proxy_pending {
            self.reconcile_system_proxy(cx);
        }
        self.proxy_status = "Verifying…".into();
        self.proxy_validation_status = t("status.verifying").into();
        let revision = self.validation_revision;
        let direct = self.proxy_mode == ProxyMode::Direct;
        let task = self.tokio_handle.spawn(verify(listeners.http(), direct));
        self.validation_task = Some(task.abort_handle());
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            weak.update(cx, |this, cx| {
                if this.validation_revision != revision || !this.proxy_running {
                    return;
                }
                this.validation_task = None;
                this.proxy_verifying = false;
                let name = this
                    .active_proxy_node
                    .and_then(|i| this.nodes.get(i))
                    .map_or("", |node| node.name.as_str());
                match result {
                    Ok(Ok(summary)) => {
                        this.proxy_verified = true;
                        this.connected_since
                            .get_or_insert_with(std::time::Instant::now);
                        this.proxy_status = if direct {
                            t("status.direct").into()
                        } else {
                            format!("{} — {name}", t("status.connected"))
                        };
                        this.proxy_validation_status = format!("✓ {summary}");
                        if this.auto_system_proxy
                            && (this.system_proxy_pending || !this.system_proxy_managed_by_app)
                        {
                            this.reconcile_system_proxy(cx);
                        }
                        this.start_requested_tun(cx);
                    }
                    _ => {
                        this.proxy_status = format!("⚠ {} — {name}", t("status.unreachable"));
                        this.proxy_validation_status = t("connection.failed").into();
                        this.reconcile_system_proxy(cx);
                        if this.tun_requested {
                            this.tun_requested = false;
                            this.tun_status = t("connection.failed").into();
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn release_listeners(&mut self, cx: &mut Context<Self>) {
        self.cancel_validation();
        self.live_listeners = None;
        self.proxy_running = false;
        self.connected_since = None;
        self.proxy_stats = None;
        self.proxy_health_tx = None;
        self.proxy_swappable = None;
        self.active_proxy_node = None;
        self.health_status.clear();
        self.proxy_validation_status.clear();
        self.reconcile_system_proxy(cx);
        if self.tun_mode_on() {
            self.stop_tun(cx);
        }
    }

    pub(crate) fn stop_proxy(&mut self, cx: &mut Context<Self>) {
        self.auto_select_best = false;
        self.reconnect_pending = false;
        if let Some(stop) = self.proxy_stop_tx.take() {
            self.proxy_stopping = true;
            let _ = stop.send(());
        }
        self.release_listeners(cx);
        self.proxy_status = "Disconnecting...".into();
        self.schedule_persist(cx);
        cx.notify();
    }

    /// Wait for service.stop() rather than sleeping for an arbitrary bind delay.
    pub(crate) fn restart_proxy_with_current_state(&mut self, cx: &mut Context<Self>) {
        if !self.proxy_running {
            return;
        }
        let restore_tun = self.tun_mode_on();
        let active = self.active_proxy_node;
        self.stop_proxy(cx);
        self.reconnect_pending = true;
        self.tun_requested = restore_tun;
        // A highlighted row is not an instruction to change the live exit.
        self.selected_node = active.or(self.selected_node);
        self.schedule_persist(cx);
    }

    pub(super) fn auto_connect_on_startup(&mut self, cx: &mut Context<Self>, restore_tun: bool) {
        self.start_proxy(cx);
        self.tun_requested = self.proxy_running && restore_tun;
    }

    pub(crate) fn tun_mode_on(&self) -> bool {
        self.tun_requested || self.tun_stop_tx.is_some() || self.elevation_pending
    }

    pub(super) fn start_requested_tun(&mut self, cx: &mut Context<Self>) {
        if self.tun_requested
            && self.proxy_verified
            && !self.tun_starting
            && !self.tun_enabled
            && !self.elevation_pending
        {
            self.tun_requested = false;
            self.start_tun(cx);
        }
    }

    pub(crate) fn set_tun_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.elevation_pending {
            return;
        }
        if !on {
            self.stop_tun(cx);
            return;
        }
        if self.tun_mode_on() {
            return;
        }
        if !self.proxy_running {
            self.start_proxy(cx);
        } else if !self.proxy_verified && !self.proxy_verifying {
            self.retry_validation(cx);
        }
        if self.proxy_running || self.reconnect_pending {
            self.tun_requested = true;
            self.start_requested_tun(cx);
        } else {
            self.tun_status.clone_from(&self.proxy_status);
        }
        cx.notify();
    }

    pub(crate) fn toggle_tun(&mut self, cx: &mut Context<Self>) {
        self.set_tun_mode(!self.tun_mode_on(), cx);
    }
}
