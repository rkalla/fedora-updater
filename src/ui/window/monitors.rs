//! Background monitors and side-tasks: reboot watcher, cleanup, history, capability, and release probes.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use libadwaita::Toast;

use fedora_updater::backend::cleanup::CleanupPlan;
use fedora_updater::backend::logind::{self, RebootProbe};
use fedora_updater::backend::{dnf_dbus, fwupd_dbus, gnome_extensions};
use fedora_updater::console::ConsoleBuffer;
use fedora_updater::model::{format_bytes, DetailView, UpdateSource};
use fedora_updater::orchestrator::{
    discover_cleanup, load_history_system, probe_source_availability_for_host, run_cleanup,
    run_systemctl_reboot, CleanupRunOutcome, SourceAvailability, WorkCancel, WorkerMsg,
};
use fedora_updater::presenter::{
    format_issue_diagnostics, phase_diagnostic_summary, reboot_ready_notification,
    DesktopNotification, HostEnvironment, IssueDiagnostics, RebootMonitorState,
    COMPLETION_NOTIFICATION_ID,
};
use fedora_updater::state::{AppState, Event, Phase};

use super::super::preview;
use super::dispatch::dispatch;
use super::render::{paint_history_chrome, render, sync_cleanup_cards, sync_sidebar_categories};
use super::widgets::Widgets;

pub(super) fn spawn_history_load(widgets: &Rc<Widgets>) {
    if cfg!(test) || preview::initial_config().is_some() {
        return;
    }
    widgets.history_view.set_loading(true);
    paint_history_chrome(widgets, 0, 0);
    let (tx, rx) = async_channel::bounded::<Vec<dnf_dbus::HistoryEntry>>(1);
    std::thread::spawn(move || {
        let entries = load_history_system(50);
        let _ = tx.send_blocking(entries);
    });
    let widgets = widgets.clone();
    glib::spawn_future_local(async move {
        if let Ok(entries) = rx.recv().await {
            widgets.history_loaded.set(true);
            let (matched, total) = widgets.history_view.set_entries(entries);
            if widgets.detail_view.get() == DetailView::History {
                paint_history_chrome(&widgets, matched, total);
            }
        }
    });
}

pub(super) fn spawn_native_capability_probe(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
) {
    let ostree = widgets.ostree_booted.get();
    let (tx, rx) = async_channel::bounded::<(bool, bool, BTreeMap<String, SourceAvailability>)>(1);
    std::thread::spawn(move || {
        let dnf = !ostree && dnf_dbus::is_available();
        let fwupd = fwupd_dbus::is_available();
        let gnome_ext = gnome_extensions::is_available();
        let availability = probe_source_availability_for_host(ostree, dnf, fwupd, gnome_ext);
        let _ = tx.send_blocking((dnf, fwupd, availability));
    });
    let state = state.clone();
    let console = console.clone();
    let widgets = widgets.clone();
    glib::spawn_future_local(async move {
        if let Ok((dnf, fwupd, availability)) = rx.recv().await {
            widgets.native_dnf_available.set(dnf);
            widgets.native_fwupd_available.set(fwupd);
            *widgets.source_availability.borrow_mut() = availability;
            widgets.sidebar.set_history_available(dnf || fwupd);
            sync_sidebar_categories(&widgets, &state.borrow());
            render(&state.borrow(), &console.borrow(), &widgets);
        }
    });
}

pub(super) fn build_live_issue_diagnostics(
    widgets: &Widgets,
    state: &AppState,
    console: &ConsoleBuffer,
) -> String {
    let ostree_booted = widgets.ostree_booted.get();
    let prefs = widgets.prefs.borrow();
    let config = prefs.source_config();
    let enabled_sources = UpdateSource::pref_sources_for_host(ostree_booted)
        .into_iter()
        .filter(|src| config.is_enabled(*src))
        .map(|src| src.pref_key().to_string())
        .collect();
    let custom_hooks_enabled = prefs.custom_hooks.iter().filter(|h| h.enabled).count();
    let available_sources = widgets
        .source_availability
        .borrow()
        .values()
        .filter(|avail| avail.installed)
        .map(|avail| avail.pref_key.to_string())
        .collect();

    let recent_runs = if widgets.persist_prefs.get() {
        fedora_updater::run_log::default_log_path()
            .map(|path| fedora_updater::run_log::read_recent_runs(&path, 2))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    format_issue_diagnostics(&IssueDiagnostics {
        app_version: fedora_updater::APP_VERSION.to_string(),
        host: HostEnvironment::probe(),
        ostree_booted,
        native_dnf_available: widgets.native_dnf_available.get(),
        native_fwupd_available: widgets.native_fwupd_available.get(),
        enabled_sources,
        available_sources,
        custom_hooks_enabled,
        phase_summary: phase_diagnostic_summary(&state.phase),
        activity_log_lines: console.len(),
        recent_runs,
    })
}

pub(super) fn maybe_send_completion_notification(
    w: &Widgets,
    notif: Option<DesktopNotification>,
) -> bool {
    let Some(notif) = notif else {
        return false;
    };
    if w.window.is_active() {
        return false;
    }
    if let Some(app) = w.window.application() {
        let g_notif = gio::Notification::new(&notif.title);
        g_notif.set_body(Some(&notif.body));
        app.send_notification(Some(notif.id), &g_notif);
    }
    *w.last_notification_title.borrow_mut() = Some(notif.title);
    w.notification_sent.set(true);
    true
}

pub(super) fn withdraw_completion_notification(w: &Widgets) {
    if let Some(app) = w.window.application() {
        app.withdraw_notification(COMPLETION_NOTIFICATION_ID);
    }
    *w.last_notification_title.borrow_mut() = None;
    w.notification_sent.set(false);
}

pub(super) fn stop_reboot_monitor(w: &Widgets) {
    w.reboot_watcher_gen
        .set(w.reboot_watcher_gen.get().wrapping_add(1));
    if let Some(handle) = w.reboot_watcher.borrow_mut().take() {
        handle.stop();
    }
    *w.reboot_monitor.borrow_mut() = RebootMonitorState::default();
}

pub(super) fn cancel_pending_auto_reboot(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Widgets,
) -> bool {
    let cancelled = widgets.reboot_monitor.borrow_mut().cancel_auto_reboot();
    if cancelled {
        widgets
            .toast
            .add_toast(Toast::new("Automatic restart cancelled"));
        render(&state.borrow(), &console.borrow(), widgets);
    }
    cancelled
}

pub(super) fn apply_reboot_probe(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Widgets,
    probe: RebootProbe,
    on_auto_reboot: impl FnOnce(bool),
) {
    let packages = {
        let borrowed = state.borrow();
        let Phase::Done { packages, .. } = &borrowed.phase else {
            return;
        };
        packages.clone()
    };

    let (effects, saw_waiting) = {
        let mut monitor = widgets.reboot_monitor.borrow_mut();
        let effects = monitor.apply_probe(probe);
        (effects, monitor.saw_waiting)
    };

    render(&state.borrow(), &console.borrow(), widgets);

    if effects.notify_ready {
        maybe_send_completion_notification(widgets, Some(reboot_ready_notification(&packages)));
    }
    if effects.trigger_auto_reboot {
        on_auto_reboot(saw_waiting);
    }
}

pub(super) fn start_reboot_monitor(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    worker_tx: &async_channel::Sender<WorkerMsg>,
    auto_reboot: bool,
) {
    if preview::initial_config().is_some() {
        return;
    }
    stop_reboot_monitor(widgets);
    if auto_reboot {
        widgets.reboot_monitor.borrow_mut().arm_auto_reboot();
    }
    let gen = widgets.reboot_watcher_gen.get();
    let (probe_tx, probe_rx) = async_channel::bounded::<RebootProbe>(8);
    let handle = logind::spawn_reboot_watcher(probe_tx);
    *widgets.reboot_watcher.borrow_mut() = Some(handle);

    let state = state.clone();
    let console = console.clone();
    let widgets = widgets.clone();
    let worker_tx = worker_tx.clone();
    glib::spawn_future_local(async move {
        while let Ok(probe) = probe_rx.recv().await {
            if widgets.reboot_watcher_gen.get() != gen {
                break;
            }
            if !matches!(state.borrow().phase, Phase::Done { .. }) {
                break;
            }
            apply_reboot_probe(&state, &console, &widgets, probe, |waited| {
                let toast_msg = if waited {
                    "Background tasks finished. Rebooting…"
                } else {
                    "Updates installed. Rebooting…"
                };
                widgets.toast.add_toast(Toast::new(toast_msg));
                run_systemctl_reboot(worker_tx.clone());
            });
        }
    });
}

pub(super) fn cancel_cleanup_work(w: &Widgets) {
    if let Some(token) = w.cleanup_cancel.borrow_mut().take() {
        token.cancel();
    }
}

pub(super) fn spawn_cleanup_discovery(state: &Rc<RefCell<AppState>>, widgets: &Rc<Widgets>) {
    if widgets.cleanup_running.get() {
        return;
    }
    cancel_cleanup_work(widgets);
    let cancel = WorkCancel::new();
    *widgets.cleanup_cancel.borrow_mut() = Some(cancel.clone());
    let config = widgets.prefs.borrow().source_config();
    let (tx, rx) = async_channel::bounded::<Result<CleanupPlan, String>>(1);
    let cancel_bg = cancel.clone();
    std::thread::spawn(move || {
        let res = discover_cleanup(&config, Some(&cancel_bg));
        let _ = tx.send_blocking(res);
    });
    let state = state.clone();
    let widgets = widgets.clone();
    glib::spawn_future_local(async move {
        if let Ok(res) = rx.recv().await {
            if !cancel.is_cancelled() {
                if let Ok(plan) = res {
                    *widgets.cleanup_plan.borrow_mut() = Some(plan);
                }
                *widgets.cleanup_cancel.borrow_mut() = None;
            }
            sync_cleanup_cards(&widgets, &state.borrow());
        }
    });
}

pub(super) fn spawn_cleanup_run(
    widgets: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    plan: CleanupPlan,
    worker_tx: async_channel::Sender<WorkerMsg>,
) {
    cancel_cleanup_work(widgets);
    let cancel = WorkCancel::new();
    *widgets.cleanup_cancel.borrow_mut() = Some(cancel.clone());
    widgets.cleanup_running.set(true);
    sync_cleanup_cards(widgets, &state.borrow());

    let config = widgets.prefs.borrow().source_config();
    let (tx, rx) = async_channel::bounded::<CleanupRunOutcome>(1);
    let cancel_bg = cancel.clone();
    std::thread::spawn(move || {
        let outcome = run_cleanup(&plan, &config, Some(&cancel_bg), Some(&worker_tx));
        let _ = tx.send_blocking(outcome);
    });

    let widgets = widgets.clone();
    let state = state.clone();
    glib::spawn_future_local(async move {
        if let Ok(outcome) = rx.recv().await {
            widgets.cleanup_running.set(false);
            *widgets.cleanup_cancel.borrow_mut() = None;
            if !outcome.cancelled && !cancel.is_cancelled() {
                *widgets.cleanup_plan.borrow_mut() = Some(outcome.remaining_plan.clone());
                let msg = if !outcome.failed_steps.is_empty() {
                    format!(
                        "Cleanup finished with warnings: {}",
                        outcome.failed_steps.join("; ")
                    )
                } else if outcome.removed_count > 0 {
                    let noun = if outcome.removed_count == 1 {
                        "item"
                    } else {
                        "items"
                    };
                    if outcome.reclaimed_bytes > 0 {
                        format!(
                            "Cleaned up {} unused {noun} ({} reclaimed)",
                            outcome.removed_count,
                            format_bytes(outcome.reclaimed_bytes)
                        )
                    } else {
                        format!("Cleaned up {} unused {noun}", outcome.removed_count)
                    }
                } else {
                    "Unused cleanup finished".to_string()
                };
                widgets.toast.add_toast(Toast::new(&msg));
            }
            sync_cleanup_cards(&widgets, &state.borrow());
        }
    });
}

pub(super) fn spawn_release_lookup(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
) {
    let (tx, rx) =
        async_channel::bounded::<Option<fedora_updater::release_upgrade::ReleaseOffer>>(1);
    std::thread::spawn(move || {
        let offer = fedora_updater::release_upgrade::lookup_installed();
        let _ = tx.send_blocking(offer);
    });
    let state = state.clone();
    let console = console.clone();
    let widgets = widgets.clone();
    glib::spawn_future_local(async move {
        if let Ok(offer) = rx.recv().await {
            let _ = dispatch(
                &state,
                &console,
                &widgets,
                Event::ReleaseNoted {
                    version: offer.as_ref().map(|offer| offer.version),
                    days_since_release: offer.and_then(|offer| offer.days_since_release),
                },
                true,
            );
        }
    });
}
