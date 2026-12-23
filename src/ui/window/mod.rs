//! Main application window — thin view over the pure state machine.

mod dispatch;
mod monitors;
mod render;
mod widgets;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::Builder;
use libadwaita::prelude::*;
use libadwaita::{Application, ApplicationWindow, Breakpoint, Toast};

use fedora_updater::backend::hooks::CustomHook;
use fedora_updater::backend::rpm_ostree;
use fedora_updater::console::ConsoleBuffer;
use fedora_updater::model::{ApplyMode, DetailView, IdleScreen, RetryAction};
use fedora_updater::orchestrator::{
    cancel_background_work, default_source_availability_for_host, release_privileges,
    run_systemctl_reboot, WorkerMsg,
};
use fedora_updater::state::{AppState, Event, Phase};

use super::{dialogs, obj, preferences, prefs, preview, sidebar};
use dispatch::{
    begin_apply, clear_console, dispatch, handle_worker, start_check, stop_apply,
    trigger_apply_from_ready,
};
use monitors::{
    build_live_issue_diagnostics, cancel_cleanup_work, cancel_pending_auto_reboot,
    spawn_cleanup_discovery, spawn_cleanup_run, spawn_history_load, spawn_native_capability_probe,
    spawn_release_lookup, stop_reboot_monitor, withdraw_completion_notification,
};
use render::{
    apply_header_subtitle, apply_source_filter, close_inspector, is_compact_viewport,
    open_or_toggle_inspector, paint_activity_log_chrome, paint_history_chrome,
    refresh_quiet_chrome, render, reset_filters, switch_detail_view, sync_shell_layout,
    sync_sidebar_categories, update_ready_filter_chrome, update_ready_selection_chrome,
};
use widgets::{widgets_from_builder, Widgets, WINDOW_UI};

fn capture_window_prefs(w: &Widgets) -> prefs::UiPrefs {
    let mut current = w.prefs.borrow().clone();
    current.sidebar_open = w.sidebar_open.get();
    if !w.window.is_maximized() && !w.window.is_fullscreen() {
        let (default_w, default_h) = w.window.default_size();
        let width = if w.window.width() > 0 {
            w.window.width()
        } else {
            default_w
        };
        let height = if w.window.height() > 0 {
            w.window.height()
        } else {
            default_h
        };
        if width >= prefs::MIN_WINDOW_WIDTH {
            current.window_width = width;
        }
        if height >= prefs::MIN_WINDOW_HEIGHT {
            current.window_height = height;
        }
    }
    let normalized = current.normalized();
    *w.prefs.borrow_mut() = normalized.clone();
    normalized
}

fn schedule_prefs_save(w: &Rc<Widgets>) {
    if !w.persist_prefs.get() {
        return;
    }
    capture_window_prefs(w);
    if let Some(source) = w.prefs_save_source.borrow_mut().take() {
        source.remove();
    }
    let weak = Rc::downgrade(w);
    let source = glib::timeout_add_local_once(Duration::from_millis(350), move || {
        let Some(widgets) = weak.upgrade() else {
            return;
        };
        *widgets.prefs_save_source.borrow_mut() = None;
        if widgets.persist_prefs.get() {
            let latest = capture_window_prefs(&widgets);
            let _ = prefs::save(&latest);
        }
    });
    *w.prefs_save_source.borrow_mut() = Some(source);
}

fn flush_prefs_on_close(w: &Widgets) {
    if let Some(source) = w.prefs_save_source.borrow_mut().take() {
        source.remove();
    }
    if !w.persist_prefs.get() {
        return;
    }
    let latest = capture_window_prefs(w);
    let _ = prefs::save(&latest);
}

fn apply_source_preference_change(
    w: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    pref_key: &str,
    enabled: bool,
) {
    w.prefs.borrow_mut().set_source_enabled(pref_key, enabled);
    if let Some(source) = w.prefs_save_source.borrow_mut().take() {
        source.remove();
    }
    if w.persist_prefs.get() {
        let latest = capture_window_prefs(w);
        let _ = prefs::save(&latest);
    }
    sync_sidebar_categories(w, &state.borrow());
}

fn apply_custom_hooks_preference_change(
    w: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    hooks: &[CustomHook],
) {
    w.prefs.borrow_mut().custom_hooks = hooks
        .iter()
        .map(CustomHook::normalized)
        .filter(CustomHook::is_valid)
        .collect();
    if let Some(source) = w.prefs_save_source.borrow_mut().take() {
        source.remove();
    }
    if w.persist_prefs.get() {
        let latest = capture_window_prefs(w);
        let _ = prefs::save(&latest);
    }
    sync_sidebar_categories(w, &state.borrow());
}

fn apply_run_log_preference_change(w: &Rc<Widgets>, update: preferences::RunLogPrefsUpdate) {
    {
        let mut prefs = w.prefs.borrow_mut();
        prefs.run_log_enabled = update.enabled;
        prefs.log_retention_days =
            fedora_updater::run_log::normalize_retention_days(update.retention_days);
        prefs.log_preserve_before_ts = update.preserve_before_ts;
    }
    if let Some(source) = w.prefs_save_source.borrow_mut().take() {
        source.remove();
    }
    if w.persist_prefs.get() {
        let latest = capture_window_prefs(w);
        let _ = prefs::save(&latest);
    }
}

fn toggle_sidebar(w: &Rc<Widgets>) {
    if is_compact_viewport(w) {
        w.split_view.set_show_content(!w.split_view.shows_content());
        sync_shell_layout(w);
    } else {
        let next = !w.sidebar_open.get();
        w.sidebar_open.set(next);
        sync_shell_layout(w);
        schedule_prefs_save(w);
    }
}

fn apply_preview_config(cfg: &preview::PreviewConfig, w: &Widgets) {
    w.ostree_booted.set(cfg.ostree_booted);
    *w.source_availability.borrow_mut() = default_source_availability_for_host(cfg.ostree_booted);
    w.sidebar.set_ostree_mode(cfg.ostree_booted);
    w.activity_log.set_ostree_mode(cfg.ostree_booted);
    w.sidebar_open.set(cfg.sidebar_open);
    w.detail_view.set(cfg.detail_view);
    w.sidebar.select_view(cfg.detail_view);
    if cfg.enable_native_capabilities {
        w.native_dnf_available.set(!cfg.ostree_booted);
        w.native_fwupd_available.set(true);
        w.sidebar.set_history_available(true);
    }
    if !cfg.sample_history.is_empty() {
        w.history_view.set_entries(cfg.sample_history.clone());
        w.history_loaded.set(true);
    }
    for (bps, done, total) in &cfg.sample_throughput {
        w.sidebar
            .push_throughput_sample(*bps, Some((*done, *total)));
    }
    if cfg.expand_completed {
        w.ignore_expand.set(true);
        w.run_completed_user_open.set(true);
        w.run_completed.set_enable_expansion(true);
        w.run_completed.set_expanded(true);
        w.ignore_expand.set(false);
    }
    if !cfg.sample_custom_hooks.is_empty() {
        w.prefs.borrow_mut().custom_hooks = cfg.sample_custom_hooks.clone();
    }
    *w.cleanup_plan.borrow_mut() = cfg.sample_cleanup.clone();
    *w.reboot_monitor.borrow_mut() = cfg.sample_reboot_monitor.clone();
}

pub fn build(app: &Application) {
    let preview_cfg = preview::initial_config();
    let is_preview = preview_cfg.is_some();
    let initial_state = preview_cfg
        .as_ref()
        .map(|cfg| cfg.state.clone())
        .unwrap_or_default();
    let state = Rc::new(RefCell::new(initial_state));
    let console = Rc::new(RefCell::new(preview::initial_console()));

    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("../../style.css"));
    gtk::style_context_add_provider_for_display(
        &gtk::gdk::Display::default().expect("display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let builder = Builder::from_string(WINDOW_UI);
    let window: ApplicationWindow = obj(&builder, "window");
    window.set_application(Some(app));

    let loaded_prefs = prefs::load();
    window.set_default_size(loaded_prefs.window_width, loaded_prefs.window_height);

    let widgets = widgets_from_builder(&builder, window.clone());
    widgets.sidebar_open.set(loaded_prefs.sidebar_open);
    *widgets.prefs.borrow_mut() = loaded_prefs;
    widgets.persist_prefs.set(!prefs::is_persistence_disabled());
    if let Some(cfg) = preview_cfg.as_ref() {
        apply_preview_config(cfg, &widgets);
    } else {
        let ostree = rpm_ostree::is_ostree_booted();
        widgets.ostree_booted.set(ostree);
        *widgets.source_availability.borrow_mut() = default_source_availability_for_host(ostree);
    }
    sync_sidebar_categories(&widgets, &state.borrow());

    let about = gio::SimpleAction::new("about", None);
    {
        let window = window.clone();
        about.connect_activate(move |_, _| dialogs::present_about(&window));
    }
    window.add_action(&about);

    let report_issue = gio::SimpleAction::new("report-issue", None);
    {
        let widgets = widgets.clone();
        let state = state.clone();
        let console = console.clone();
        report_issue.connect_activate(move |_, _| {
            let diagnostics =
                build_live_issue_diagnostics(&widgets, &state.borrow(), &console.borrow());
            dialogs::present_report_issue(&widgets.window, &diagnostics);
        });
    }
    window.add_action(&report_issue);

    app.set_accels_for_action("win.preferences", &["<Primary>comma"]);

    let toggle_sidebar_action = gio::SimpleAction::new("toggle-sidebar", None);
    {
        let widgets = widgets.clone();
        toggle_sidebar_action.connect_activate(move |_, _| toggle_sidebar(&widgets));
    }
    window.add_action(&toggle_sidebar_action);
    app.set_accels_for_action("win.toggle-sidebar", &["F9", "<Primary>backslash"]);

    let focus_search = gio::SimpleAction::new("focus-search", None);
    {
        let state = state.clone();
        let widgets = widgets.clone();
        focus_search.connect_activate(move |_, _| focus_active_search(&state.borrow(), &widgets));
    }
    window.add_action(&focus_search);
    app.set_accels_for_action("win.focus-search", &["<Primary>f"]);

    wire_breakpoints(&widgets, &builder);
    wire_observatory_views(&widgets, &state, &console);

    let idle_btn = widgets.idle_btn.clone();
    let header_refresh = widgets.header_refresh.clone();
    let ready_update = widgets.ready_update.clone();
    let auth_cancel = widgets.auth_cancel.clone();
    let done_btn = widgets.done_btn.clone();
    let done_retry_btn = widgets.done_retry_btn.clone();
    let fail_retry = widgets.fail_retry.clone();

    wire_console(&widgets, &console);
    wire_expander(&widgets);

    let (tx, rx) = async_channel::unbounded::<WorkerMsg>();

    let refresh_action = gio::SimpleAction::new("refresh", None);
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        refresh_action.connect_activate(move |_, _| {
            let can_refresh = matches!(
                state.borrow().phase,
                Phase::Ready { .. }
                    | Phase::Idle(IdleScreen::Current { .. } | IdleScreen::Warning { .. })
            );
            if can_refresh {
                start_check(&state, &console, &widgets, tx.clone(), false);
            }
        });
    }
    window.add_action(&refresh_action);
    app.set_accels_for_action("win.refresh", &["<Primary>r", "F5"]);

    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        idle_btn.connect_clicked(move |_| {
            start_check(&state, &console, &widgets, tx.clone(), false);
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        header_refresh.connect_clicked(move |_| {
            start_check(&state, &console, &widgets, tx.clone(), false);
        });
    }
    wire_upgrade_buttons(&widgets, &state);
    wire_cleanup_buttons(&widgets, &state, &tx);
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        fail_retry.connect_clicked(move |_| {
            let retry = match &state.borrow().phase {
                Phase::Failed { retry, .. } => *retry,
                _ => return,
            };
            match retry {
                RetryAction::Reboot => {
                    widgets.toast.add_toast(Toast::new("Rebooting…"));
                    run_systemctl_reboot(tx.clone());
                }
                RetryAction::RetryApply => {
                    begin_apply(&state, &console, &widgets, tx.clone());
                }
                RetryAction::CheckAgain => {
                    start_check(&state, &console, &widgets, tx.clone(), false);
                }
            }
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        done_retry_btn.connect_clicked(move |_| {
            start_check(&state, &console, &widgets, tx.clone(), false);
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        ready_update.connect_clicked(move |_| {
            trigger_apply_from_ready(&state, &console, &widgets, tx.clone());
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let w_cb = widgets.clone();
        let tx = tx.clone();
        widgets.ready_split_update.connect_clicked(move |_| {
            trigger_apply_from_ready(&state, &console, &w_cb, tx.clone());
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let run_stop = widgets.run_stop.clone();
        run_stop.connect_clicked(move |_| {
            let applying = matches!(
                &state.borrow().phase,
                Phase::Running(running) if running.is_applying()
            );
            let running = matches!(state.borrow().phase, Phase::Running(_));
            if applying {
                let state = state.clone();
                let console = console.clone();
                let widgets_for_cb = widgets.clone();
                dialogs::prompt_stop_during_transaction(&widgets.window, move || {
                    let borrowed = state.borrow();
                    let Phase::Running(running) = &borrowed.phase else {
                        return;
                    };
                    let during = running.is_applying();
                    drop(borrowed);
                    stop_apply(&state, &console, &widgets_for_cb, during);
                });
            } else if running {
                stop_apply(&state, &console, &widgets, false);
            }
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        auth_cancel.connect_clicked(move |_| {
            cancel_background_work();
            clear_console(&console, &widgets);
            let _ = dispatch(&state, &console, &widgets, Event::CancelAuth, true);
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        done_btn.connect_clicked(move |_| {
            let clean_done = matches!(state.borrow().phase, Phase::Done { failed: 0, .. });
            if clean_done {
                clear_console(&console, &widgets);
            }
            let _ = dispatch(&state, &console, &widgets, Event::ResetToIdle, true);
        });
    }
    {
        let window = widgets.window.clone();
        widgets
            .done_problem_banner
            .connect_button_clicked(move |_| {
                let _ = WidgetExt::activate_action(&window, "win.view-log", None);
            });
    }
    {
        let window = widgets.window.clone();
        widgets.ready_banner.connect_button_clicked(move |_| {
            let _ = WidgetExt::activate_action(&window, "win.view-log", None);
        });
    }
    {
        let window = widgets.window.clone();
        widgets.run_stall.connect_button_clicked(move |_| {
            let _ = WidgetExt::activate_action(&window, "win.view-log", None);
        });
    }
    {
        let tx = tx.clone();
        let widgets = widgets.clone();
        let reboot_btn = widgets.done_reboot_btn.clone();
        reboot_btn.connect_clicked(move |_| {
            widgets.toast.add_toast(Toast::new("Rebooting…"));
            run_systemctl_reboot(tx.clone());
        });
    }
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let cancel_btn = widgets.done_reboot_cancel_btn.clone();
        cancel_btn.connect_clicked(move |_| {
            cancel_pending_auto_reboot(&state, &console, &widgets);
        });
    }

    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let tx = tx.clone();
        glib::spawn_future_local(async move {
            while let Ok(ev) = rx.recv().await {
                handle_worker(&state, &console, &widgets, &tx, ev);
            }
        });
    }
    {
        let state = state.clone();
        let widgets = widgets.clone();
        glib::timeout_add_local(Duration::from_secs(1), move || {
            refresh_quiet_chrome(&state, &widgets);
            glib::ControlFlow::Continue
        });
    }

    {
        let widgets = widgets.clone();
        window.connect_default_width_notify(move |_| schedule_prefs_save(&widgets));
    }
    {
        let widgets = widgets.clone();
        window.connect_default_height_notify(move |_| schedule_prefs_save(&widgets));
    }
    {
        let widgets = widgets.clone();
        window.connect_is_active_notify(move |win| {
            if win.is_active() {
                withdraw_completion_notification(&widgets);
            }
        });
    }

    {
        let widgets = widgets.clone();
        window.connect_close_request(move |_| {
            flush_prefs_on_close(&widgets);
            stop_reboot_monitor(&widgets);
            cancel_cleanup_work(&widgets);
            cancel_background_work();
            release_privileges();
            glib::Propagation::Proceed
        });
    }

    {
        let hooked = widgets.clone();
        let idle_btn = hooked.idle_btn.clone();
        idle_btn.connect_map(move |btn| {
            if hooked.focus_idle_check.get() {
                btn.grab_focus();
            }
        });
    }

    sync_shell_layout(&widgets);
    render(&state.borrow(), &console.borrow(), &widgets);
    if !is_preview {
        spawn_release_lookup(&state, &console, &widgets);
        spawn_native_capability_probe(&state, &console, &widgets);
        spawn_cleanup_discovery(&state, &widgets);
    }
    {
        let hooked = widgets.clone();
        glib::idle_add_local_once(move || {
            if hooked.focus_idle_check.get() {
                hooked.idle_btn.grab_focus();
            }
        });
    }
    window.present();
    preview::maybe_schedule_screenshot(&window);
}

fn wire_breakpoints(widgets: &Rc<Widgets>, builder: &Builder) {
    let compact_bp: Breakpoint = obj(builder, "compact_breakpoint");
    {
        let widgets = widgets.clone();
        compact_bp.connect_apply(move |_| {
            widgets.compact.set(true);
            sync_shell_layout(&widgets);
        });
    }
    {
        let widgets = widgets.clone();
        compact_bp.connect_unapply(move |_| {
            widgets.compact.set(false);
            sync_shell_layout(&widgets);
        });
    }

    let narrow_bp: Breakpoint = obj(builder, "narrow_breakpoint");
    {
        let widgets = widgets.clone();
        narrow_bp.connect_apply(move |_| {
            widgets.narrow.set(true);
            apply_header_subtitle(&widgets);
            sync_shell_layout(&widgets);
        });
    }
    {
        let widgets = widgets.clone();
        narrow_bp.connect_unapply(move |_| {
            widgets.narrow.set(false);
            apply_header_subtitle(&widgets);
            sync_shell_layout(&widgets);
        });
    }
}

fn focus_active_search(state: &AppState, w: &Widgets) {
    match w.detail_view.get() {
        DetailView::ActivityLog => {
            w.activity_log.search_entry().grab_focus();
        }
        DetailView::History => {
            w.history_view.search_entry().grab_focus();
        }
        DetailView::Updates => {
            if matches!(&state.phase, Phase::Ready { packages, .. } if !packages.is_empty()) {
                w.ready_search.grab_focus();
            }
        }
    }
}

fn wire_shell_controls(widgets: &Rc<Widgets>) {
    {
        let sidebar_toggle = widgets.sidebar_toggle.clone();
        let widgets = widgets.clone();
        sidebar_toggle.connect_toggled(move |btn| {
            if widgets.ignore_sidebar_toggle.get() {
                return;
            }
            if is_compact_viewport(&widgets) {
                widgets.split_view.set_show_content(!btn.is_active());
                sync_shell_layout(&widgets);
            } else {
                widgets.sidebar_open.set(btn.is_active());
                sync_shell_layout(&widgets);
                schedule_prefs_save(&widgets);
            }
        });
    }
    {
        let sidebar_close_btn = widgets.sidebar_close_btn.clone();
        let widgets = widgets.clone();
        sidebar_close_btn.connect_clicked(move |_| {
            widgets.split_view.set_show_content(true);
            sync_shell_layout(&widgets);
        });
    }
    {
        let split_view = widgets.split_view.clone();
        let widgets = widgets.clone();
        split_view.connect_show_content_notify(move |_| {
            sync_shell_layout(&widgets);
        });
    }
    {
        let window = widgets.window.clone();
        let widgets = widgets.clone();
        let key = gtk::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Escape {
                if widgets.console_sheet.is_open() {
                    widgets.console_sheet.set_open(false);
                    return glib::Propagation::Stop;
                }
                if widgets.inspector_split.shows_sidebar() {
                    close_inspector(&widgets);
                    return glib::Propagation::Stop;
                }
                if widgets.split_view.is_collapsed() && !widgets.split_view.shows_content() {
                    widgets.split_view.set_show_content(true);
                    sync_shell_layout(&widgets);
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        window.add_controller(key);
    }
}

fn register_view_actions(
    widgets: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
) {
    let view_log = gio::SimpleAction::new("view-log", None);
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        view_log.connect_activate(move |_, _| {
            switch_detail_view(&state, &console, &widgets, DetailView::ActivityLog);
        });
    }
    widgets.window.add_action(&view_log);

    let view_history = gio::SimpleAction::new("view-history", None);
    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        view_history.connect_activate(move |_, _| {
            switch_detail_view(&state, &console, &widgets, DetailView::History);
            if !widgets.history_loaded.get() {
                spawn_history_load(&widgets);
            }
        });
    }
    widgets.window.add_action(&view_history);

    let apply_mode_action = gio::SimpleAction::new_stateful(
        "apply-mode",
        Some(glib::VariantTy::STRING),
        &"live".to_variant(),
    );
    {
        let widgets = widgets.clone();
        apply_mode_action.connect_activate(move |action, param| {
            let Some(name) = param.and_then(|v| v.str()) else {
                return;
            };
            let (mode, canonical) = match name {
                "live-reboot" => (ApplyMode::LiveAndReboot, "live-reboot"),
                "offline" => (ApplyMode::OfflineOnReboot, "offline"),
                "download-only" => (ApplyMode::DownloadOnly, "download-only"),
                _ => (ApplyMode::Live, "live"),
            };
            action.set_state(&canonical.to_variant());
            widgets.apply_mode.set(mode);
            update_ready_selection_chrome(&widgets);
        });
    }
    widgets.window.add_action(&apply_mode_action);

    let preferences_action = gio::SimpleAction::new("preferences", None);
    {
        let widgets = widgets.clone();
        let state = state.clone();
        preferences_action.connect_activate(move |_, _| {
            let current_prefs = widgets.prefs.borrow().clone();
            let availability = widgets.source_availability.borrow().clone();
            let widgets_cb = widgets.clone();
            let state_cb = state.clone();
            let widgets_hooks = widgets.clone();
            let state_hooks = state.clone();
            let widgets_log = widgets.clone();
            preferences::present_preferences_dialog(
                &widgets.window,
                &current_prefs,
                &availability,
                move |key, enabled| {
                    apply_source_preference_change(&widgets_cb, &state_cb, key, enabled);
                },
                move |hooks| {
                    apply_custom_hooks_preference_change(&widgets_hooks, &state_hooks, hooks);
                },
                move |update| {
                    apply_run_log_preference_change(&widgets_log, update);
                },
            );
        });
    }
    widgets.window.add_action(&preferences_action);
}

fn wire_observatory_views(
    widgets: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
) {
    register_view_actions(widgets, state, console);
    wire_shell_controls(widgets);

    let close_compact_drawer = |w: &Rc<Widgets>| {
        if w.split_view.is_collapsed() {
            w.split_view.set_show_content(true);
            sync_shell_layout(w);
        }
    };

    {
        let on_source = {
            let state = state.clone();
            let console = console.clone();
            let widgets = widgets.clone();
            move |filter: sidebar::SourceFilter| {
                let count = state.borrow().packages().len();
                apply_source_filter(&widgets, filter, count);
                if widgets.detail_view.get() != DetailView::Updates {
                    switch_detail_view(&state, &console, &widgets, DetailView::Updates);
                }
                close_compact_drawer(&widgets);
            }
        };
        let on_updates = {
            let state = state.clone();
            let console = console.clone();
            let widgets = widgets.clone();
            move || {
                close_compact_drawer(&widgets);
                switch_detail_view(&state, &console, &widgets, DetailView::Updates);
            }
        };
        let on_history = {
            let state = state.clone();
            let console = console.clone();
            let widgets = widgets.clone();
            move || {
                close_compact_drawer(&widgets);
                switch_detail_view(&state, &console, &widgets, DetailView::History);
                if !widgets.history_loaded.get() {
                    spawn_history_load(&widgets);
                }
            }
        };
        let on_activity_log = {
            let state = state.clone();
            let console = console.clone();
            let widgets = widgets.clone();
            move || {
                close_compact_drawer(&widgets);
                switch_detail_view(&state, &console, &widgets, DetailView::ActivityLog);
            }
        };
        widgets
            .sidebar
            .wire_navigation(on_source, on_updates, on_history, on_activity_log);
    }

    {
        let w_cb = widgets.clone();
        widgets.ready_queue.connect_selection_changed(move || {
            update_ready_selection_chrome(&w_cb);
        });
    }
    {
        let w_cb = widgets.clone();
        widgets.ready_select_all.connect_toggled(move |btn| {
            if w_cb.ignore_select_all.get() {
                return;
            }
            w_cb.ready_queue.set_all_selected(btn.is_active());
        });
    }

    {
        let state = state.clone();
        let console = console.clone();
        let widgets = widgets.clone();
        let back_btn = widgets.back_to_updates_btn.clone();
        back_btn.connect_clicked(move |_| {
            switch_detail_view(&state, &console, &widgets, DetailView::Updates);
        });
    }

    {
        let state = state.clone();
        let widgets = widgets.clone();
        let search = widgets.ready_search.clone();
        search.connect_changed(move |entry| {
            widgets.ready_queue.set_query(&entry.text());
            let total = state.borrow().packages().len();
            update_ready_filter_chrome(&widgets, total);
        });
    }
    {
        let search = widgets.ready_search.clone();
        search.connect_stop_search(move |entry| {
            if !entry.text().is_empty() {
                entry.set_text("");
            }
        });
    }
    for btn in [
        widgets.ready_clear_filter.clone(),
        widgets.ready_empty_clear_btn.clone(),
    ] {
        let state = state.clone();
        let widgets = widgets.clone();
        btn.connect_clicked(move |_| {
            let total = state.borrow().packages().len();
            reset_filters(&widgets, total);
        });
    }

    for queue in [
        &widgets.check_queue,
        &widgets.ready_queue,
        &widgets.run_queue,
        &widgets.done_queue,
    ] {
        let widgets = widgets.clone();
        queue.connect_package_activated(move |pkg| {
            open_or_toggle_inspector(&widgets, pkg);
        });
    }

    {
        let w_cb = widgets.clone();
        widgets.inspector.connect_close(move || {
            close_inspector(&w_cb);
        });
    }
    {
        let inspector_split = widgets.inspector_split.clone();
        let w_cb = widgets.clone();
        inspector_split.connect_show_sidebar_notify(move |split| {
            if !split.shows_sidebar() && w_cb.inspected_id.borrow().is_some() {
                close_inspector(&w_cb);
            }
        });
    }

    {
        let w_cb = widgets.clone();
        widgets
            .activity_log
            .wire(console.clone(), move |matched, total| {
                if w_cb.detail_view.get() == DetailView::ActivityLog {
                    paint_activity_log_chrome(&w_cb, matched, total);
                }
            });
    }
    {
        let w_refresh = widgets.clone();
        let w_filter = widgets.clone();
        widgets.history_view.wire(
            move || spawn_history_load(&w_refresh),
            move |matched, total| {
                if w_filter.detail_view.get() == DetailView::History {
                    paint_history_chrome(&w_filter, matched, total);
                }
            },
        );
    }
}

fn wire_upgrade_buttons(widgets: &Rc<Widgets>, state: &Rc<RefCell<AppState>>) {
    for card in [
        widgets.sidebar.upgrade_card(),
        &widgets.idle_upgrade,
        &widgets.ready_upgrade,
        &widgets.done_upgrade,
    ] {
        let state = state.clone();
        let window = widgets.window.clone();
        card.action().connect_clicked(move |_| {
            let Some(version) = state.borrow().release_upgrade else {
                return;
            };
            dialogs::present_upgrade_dialog(&window, version);
        });
    }
}

fn wire_cleanup_buttons(
    widgets: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    tx: &async_channel::Sender<WorkerMsg>,
) {
    for card in [&widgets.idle_cleanup, &widgets.done_cleanup] {
        let widgets = widgets.clone();
        let state = state.clone();
        let tx = tx.clone();
        card.action().connect_clicked(move |_| {
            if widgets.cleanup_running.get() {
                return;
            }
            let Some(plan) = widgets
                .cleanup_plan
                .borrow()
                .clone()
                .filter(|p| !p.is_empty())
            else {
                return;
            };
            let widgets_confirm = widgets.clone();
            let state_confirm = state.clone();
            let tx_confirm = tx.clone();
            let plan_for_cb = plan.clone();
            dialogs::present_cleanup_confirm_dialog(&widgets.window, &plan, move || {
                spawn_cleanup_run(
                    &widgets_confirm,
                    &state_confirm,
                    plan_for_cb.clone(),
                    tx_confirm.clone(),
                );
            });
        });
    }
}

fn wire_expander(widgets: &Rc<Widgets>) {
    let widgets = widgets.clone();
    let expander = widgets.run_completed.clone();
    expander.connect_expanded_notify(move |expander| {
        if widgets.ignore_expand.get() {
            return;
        }
        widgets.run_completed_user_open.set(expander.is_expanded());
    });
}

fn wire_console(widgets: &Rc<Widgets>, console: &Rc<RefCell<ConsoleBuffer>>) {
    // Adw.BottomSheet overlays its bottom bar on top of `content`. Bind
    // `bottom-bar-height` -> `margin-bottom` (Libadwaita's documented pattern)
    // so scrollable lists and scrollbars stop cleanly above the console bar.
    widgets
        .console_sheet
        .bind_property(
            "bottom-bar-height",
            &widgets.detail_view_stack,
            "margin-bottom",
        )
        .sync_create()
        .build();

    {
        let sheet = widgets.console_sheet.clone();
        widgets.console_toggle.connect_clicked(move |_| {
            sheet.set_open(!sheet.is_open());
        });
    }
    {
        let sheet = widgets.console_sheet.clone();
        widgets.console_close_btn.connect_clicked(move |_| {
            sheet.set_open(false);
        });
    }
    {
        let full = widgets.console_full.clone();
        widgets.console_copy_btn.connect_clicked(move |btn| {
            let buf = full.buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&text);
            }
            btn.set_label("Copied");
            let btn = btn.clone();
            glib::timeout_add_local_once(Duration::from_millis(1600), move || {
                btn.set_label("Copy");
            });
        });
    }
    {
        let chevron = widgets.console_chevron.clone();
        let full = widgets.console_full.clone();
        let console = console.clone();
        widgets.console_sheet.connect_open_notify(move |sheet| {
            let open = sheet.is_open();
            if open {
                let text = console.borrow().full_text();
                full.buffer().set_text(&text);
            }
            chevron.set_icon_name(Some(if open {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            }));
        });
    }
}

// Keep all #[cfg(test)] items at the bottom so builder_ids_in_source scans
// build() and wire_breakpoints() above.
#[cfg(test)]
use dispatch::{
    begin_apply_selected, commit_session_started, handle_worker_with, handle_worker_with_reboot,
    record_console_output, sync_console_drawer,
};
#[cfg(test)]
use fedora_updater::presenter::RebootMonitorState;
#[cfg(test)]
use monitors::apply_reboot_probe;
#[cfg(test)]
use render::{can_selective_apply, paint_quiet_chrome_with, paint_release_upgrade};
#[cfg(test)]
mod tests;
