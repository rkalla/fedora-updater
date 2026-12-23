//! Authoritative state dispatch, check/apply/stop controllers, and worker message handling.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Instant, SystemTime};

use gtk::prelude::*;
use libadwaita::Toast;

use fedora_updater::console::ConsoleBuffer;
use fedora_updater::model::{ApplyMode, AuthPurpose, DetailView, IdleScreen, RetryAction};
use fedora_updater::orchestrator::{
    cancel_background_work, check_requires_helper_auth, run_apply, run_check_with_config,
    session_started_event, ApplyRequest, ApplyScope, WorkerMsg,
};
use fedora_updater::presenter::phase_completion_notification;
use fedora_updater::privilege::{kill_recorded_helper, kill_recorded_local_command};
use fedora_updater::state::{self, session_started_purpose, AppState, Event, Phase};

use super::super::{activity_log, dialogs};
use super::monitors::{
    cancel_cleanup_work, maybe_send_completion_notification, spawn_cleanup_discovery,
    spawn_release_lookup, start_reboot_monitor, stop_reboot_monitor,
};
use super::render::{
    can_selective_apply, close_inspector, paint_activity_log_chrome, render, reset_filters,
};
use super::widgets::Widgets;

pub(super) fn prepare_for_operation(console: &Rc<RefCell<ConsoleBuffer>>, widgets: &Widgets) {
    cancel_cleanup_work(widgets);
    stop_reboot_monitor(widgets);
    close_inspector(widgets);
    reset_filters(widgets, 0);
    widgets.detail_view.set(DetailView::Updates);
    widgets.sidebar.select_view(DetailView::Updates);
    widgets.detail_view_stack.set_visible_child_name("updates");
    clear_console(console, widgets);
}

pub(super) fn start_check(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
    then_apply: bool,
) {
    if !state.borrow().can_start_check() {
        let _ = dispatch(
            state,
            console,
            widgets,
            Event::StartCheck { then_apply },
            true,
        );
        return;
    }

    let config = widgets.prefs.borrow().source_config();
    let ostree = widgets.ostree_booted.get();
    if config.all_disabled_for_host(ostree) {
        widgets.toast.add_toast(Toast::new(
            "All update sources are disabled. Enable a source in Preferences.",
        ));
        let _ = dispatch(
            state,
            console,
            widgets,
            Event::Fail {
                title: "All update sources are disabled".into(),
                detail: "Enable at least one update source in Preferences (Ctrl+,) to check for updates.".into(),
                retry: RetryAction::CheckAgain,
            },
            true,
        );
        return;
    }

    prepare_for_operation(console, widgets);
    if dispatch(
        state,
        console,
        widgets,
        Event::StartCheck { then_apply },
        true,
    )
    .is_err()
    {
        return;
    }
    if !check_requires_helper_auth(ostree, widgets.native_dnf_available.get(), &config)
        && dispatch(
            state,
            console,
            widgets,
            session_started_event(AuthPurpose::Check),
            true,
        )
        .is_err()
    {
        return;
    }
    run_check_with_config(tx, config);
}

pub(super) fn trigger_apply_from_ready(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
) {
    if state.borrow().update_list_needs_refresh(SystemTime::now()) {
        let state = state.clone();
        let console = console.clone();
        let widgets_for_cb = widgets.clone();
        dialogs::prompt_stale_update_list(&widgets.window, move || {
            start_check(&state, &console, &widgets_for_cb, tx.clone(), true);
        });
        return;
    }
    let selective = {
        let st = state.borrow();
        can_selective_apply(
            st.packages(),
            widgets.native_dnf_available.get(),
            widgets.native_fwupd_available.get(),
        )
    };
    if selective {
        let selected_ids = widgets.ready_queue.selected_ids();
        if selected_ids.is_empty() {
            return;
        }
        let mode = widgets.apply_mode.get();
        begin_apply_selected(state, console, widgets, tx, selected_ids, mode);
    } else {
        begin_apply(state, console, widgets, tx);
    }
}

fn run_apply_transition(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
    event: Event,
    mode: ApplyMode,
) {
    widgets.last_output.set(None);
    *widgets.cache_cursor.borrow_mut() = None;
    widgets.sidebar.reset_throughput();
    prepare_for_operation(console, widgets);
    if dispatch(state, console, widgets, event, true).is_err() {
        return;
    }
    let request = {
        let st = state.borrow();
        ApplyRequest::new(
            st.packages().to_vec(),
            mode,
            widgets.prefs.borrow().source_config(),
            ApplyScope::from_partial_sources(st.partial_apply_sources.clone()),
        )
    };
    if request.skips_helper_auth_ui(
        widgets.native_dnf_available.get(),
        widgets.native_fwupd_available.get(),
    ) && dispatch(
        state,
        console,
        widgets,
        session_started_event(AuthPurpose::Apply),
        true,
    )
    .is_err()
    {
        return;
    }
    run_apply(tx, request);
}

pub(super) fn begin_apply(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
) {
    if !state.borrow().can_start_apply() {
        let _ = dispatch(state, console, widgets, Event::StartApply, true);
        return;
    }
    let mode = widgets.apply_mode.get();
    if mode != ApplyMode::Live {
        let ids: Vec<String> = state
            .borrow()
            .packages()
            .iter()
            .map(|p| p.id.clone())
            .collect();
        if !ids.is_empty() {
            begin_apply_selected(state, console, widgets, tx, ids, mode);
            return;
        }
    }
    run_apply_transition(
        state,
        console,
        widgets,
        tx,
        Event::StartApply,
        ApplyMode::Live,
    );
}

pub(super) fn begin_apply_selected(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
    selected_ids: Vec<String>,
    mode: ApplyMode,
) {
    if !state.borrow().can_start_selective_apply(&selected_ids) {
        let _ = dispatch(
            state,
            console,
            widgets,
            Event::StartSelectiveApply { selected_ids, mode },
            true,
        );
        return;
    }
    run_apply_transition(
        state,
        console,
        widgets,
        tx,
        Event::StartSelectiveApply { selected_ids, mode },
        mode,
    );
}

pub(super) fn dispatch(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    event: Event,
    show_toast: bool,
) -> Result<(), state::TransitionError> {
    let result = state::reduce(&mut state.borrow_mut(), event);
    match &result {
        Ok(()) => render(&state.borrow(), &console.borrow(), widgets),
        Err(e) if show_toast => {
            eprintln!("state error: {e}");
            widgets
                .toast
                .add_toast(Toast::new(&format!("Internal error: {e}")));
        }
        Err(e) => {
            eprintln!("ignored worker event: {e}");
        }
    }
    result
}

/// Stores `SessionReady` for a helper `SessionStarted`. Returns whether that
/// event was written. The caller must not hold a `Ref` on `state`: `borrow_mut`
/// panics instead of leaving the window on Authenticating.
pub(super) fn commit_session_started(
    state: &Rc<RefCell<AppState>>,
) -> Result<bool, state::TransitionError> {
    let purpose = {
        let borrowed = state.borrow();
        session_started_purpose(&borrowed.phase)
    };
    let Some(purpose) = purpose else {
        return Ok(false);
    };
    state::reduce(&mut state.borrow_mut(), session_started_event(purpose))?;
    Ok(true)
}

pub(super) fn handle_worker(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: &async_channel::Sender<WorkerMsg>,
    msg: WorkerMsg,
) {
    let check_or_apply_done = matches!(
        &msg,
        WorkerMsg::Event(Event::CheckComplete { .. } | Event::ApplyComplete { .. })
    );
    handle_worker_with_reboot(
        state,
        console,
        widgets,
        msg,
        || begin_apply(state, console, widgets, tx.clone()),
        || spawn_release_lookup(state, console, widgets),
        || start_reboot_monitor(state, console, widgets, tx, false),
        || start_reboot_monitor(state, console, widgets, tx, true),
    );
    if check_or_apply_done
        && matches!(
            state.borrow().phase,
            Phase::Idle(IdleScreen::Current { .. }) | Phase::Done { .. }
        )
    {
        spawn_cleanup_discovery(state, widgets);
    }
}

#[cfg(test)]
pub(super) fn handle_worker_with(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    msg: WorkerMsg,
    on_auto_apply: impl FnOnce(),
    on_release_lookup: impl FnOnce(),
    on_reboot_preflight: impl FnOnce(),
) {
    handle_worker_with_reboot(
        state,
        console,
        widgets,
        msg,
        on_auto_apply,
        on_release_lookup,
        on_reboot_preflight,
        || {},
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_worker_with_reboot(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    msg: WorkerMsg,
    on_auto_apply: impl FnOnce(),
    on_release_lookup: impl FnOnce(),
    on_reboot_preflight: impl FnOnce(),
    on_auto_reboot: impl FnOnce(),
) {
    let ev = match msg {
        WorkerMsg::SessionStarted => {
            match commit_session_started(state) {
                Ok(true) => render(&state.borrow(), &console.borrow(), widgets),
                Ok(false) => {}
                Err(e) => eprintln!("ignored worker event: {e}"),
            }
            return;
        }
        WorkerMsg::ConsoleLine { tag, text } => {
            record_console_output(console, widgets, &tag, &text, false);
            return;
        }
        WorkerMsg::ConsoleDraw { tag, text } => {
            record_console_output(console, widgets, &tag, &text, true);
            return;
        }
        WorkerMsg::Throughput {
            bytes_per_sec,
            downloaded_bytes,
            total_bytes,
        } => {
            widgets
                .sidebar
                .push_throughput_sample(bytes_per_sec, Some((downloaded_bytes, total_bytes)));
            return;
        }
        WorkerMsg::RunLogRecorded(entry) => {
            if widgets.persist_prefs.get() {
                let (enabled, retention_days, preserve_before_ts) = {
                    let prefs = widgets.prefs.borrow();
                    (
                        prefs.run_log_enabled,
                        prefs.log_retention_days,
                        prefs.log_preserve_before_ts,
                    )
                };
                if enabled {
                    if let Some(path) = fedora_updater::run_log::default_log_path() {
                        if let Err(err) = fedora_updater::run_log::append_and_maintain(
                            &path,
                            &entry,
                            retention_days,
                            preserve_before_ts,
                            fedora_updater::run_log::unix_now_secs(),
                        ) {
                            eprintln!("[fedora-updater] failed to write run log: {err}");
                        }
                    }
                }
            }
            return;
        }
        WorkerMsg::Event(ev) => ev,
    };

    let was_running = matches!(state.borrow().phase, Phase::Running(_));
    let check_finished = matches!(ev, Event::CheckComplete { .. });
    let apply_finished = matches!(ev, Event::ApplyComplete { .. })
        || (was_running && matches!(ev, Event::Fail { .. }));
    if matches!(ev, Event::ApplyProgress { .. }) {
        widgets.last_output.set(Some(Instant::now()));
    }

    let _ = dispatch(state, console, widgets, ev, false);

    let apply_now = if check_finished {
        let borrowed = state.borrow();
        borrowed.apply_when_ready && borrowed.can_start_apply()
    } else {
        false
    };
    if apply_now {
        on_auto_apply();
    } else {
        let notif = {
            let borrowed = state.borrow();
            phase_completion_notification(&borrowed.phase, check_finished, apply_finished)
        };
        maybe_send_completion_notification(widgets, notif);
    }
    if check_finished {
        on_release_lookup();
    }
    let auto_reboot = apply_finished
        && state.borrow().apply_mode == ApplyMode::LiveAndReboot
        && matches!(
            &state.borrow().phase,
            Phase::Done {
                failed: 0,
                failure_reasons,
                ..
            } if failure_reasons.is_empty()
        );
    if auto_reboot {
        on_auto_reboot();
    } else if apply_finished
        && matches!(
            state.borrow().phase,
            Phase::Done {
                needs_reboot: true,
                ..
            }
        )
    {
        on_reboot_preflight();
    }
}

pub(super) fn clear_console(console: &Rc<RefCell<ConsoleBuffer>>, widgets: &Widgets) {
    console.borrow_mut().clear();
    widgets.console_full.buffer().set_text("");
    widgets.console_line.set_text("Starting…");
    widgets.activity_log.clear();
    if widgets.detail_view.get() == DetailView::ActivityLog {
        paint_activity_log_chrome(widgets, 0, 0);
    }
}

pub(super) fn sync_console_drawer(w: &Widgets, show: bool) {
    if show {
        w.console_sheet.set_can_open(true);
        w.console_sheet.set_reveal_bottom_bar(true);
    } else {
        w.console_sheet.set_open(false);
        w.console_sheet.set_can_open(false);
        w.console_sheet.set_reveal_bottom_bar(false);
        w.console_chevron.set_icon_name(Some("pan-end-symbolic"));
    }
}

pub(super) fn record_console_output(
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Widgets,
    tag: &str,
    text: &str,
    live: bool,
) {
    widgets.last_output.set(Some(Instant::now()));
    let (delta, last_line) = {
        let mut buf = console.borrow_mut();
        let delta = if live {
            buf.push_live_tagged(tag, text)
        } else {
            buf.push_committed_tagged(tag, text)
        };
        (delta, buf.last_line().to_string())
    };
    widgets.console_line.set_text(&last_line);
    if widgets.console_sheet.is_open() {
        activity_log::apply_text_buffer_delta(&widgets.console_full.buffer(), delta, &last_line);
    }
    if widgets.detail_view.get() == DetailView::ActivityLog {
        let (matched, total) =
            widgets
                .activity_log
                .apply_delta(&console.borrow(), delta, &last_line);
        paint_activity_log_chrome(widgets, matched, total);
    }
}

pub(super) fn stop_apply(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    during_transaction: bool,
) {
    cancel_background_work();
    kill_recorded_helper();
    kill_recorded_local_command();
    let _ = dispatch(
        state,
        console,
        widgets,
        Event::StopApply { during_transaction },
        false,
    );
}
