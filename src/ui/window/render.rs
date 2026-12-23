//! Pure state-to-widget rendering, phase chrome, filters, and inspector/sidebar sync.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Instant;

use gtk::gio;
use gtk::prelude::*;
use gtk::{Button, Label};
use libadwaita::prelude::*;
use libadwaita::ToolbarStyle;

use fedora_updater::backend::dnf;
use fedora_updater::console::ConsoleBuffer;
use fedora_updater::model::{
    ApplyMode, DetailView, IdleScreen, Package, PackageStatus, RunPass, SourceCategory,
    UpdateSource,
};
use fedora_updater::presenter::{
    about_time_left, activity_log_subtitle, apply_cta_label, cache_activity_note,
    check_progress_for_sources, checking_footnote_of, done_clean_summary_for_packages,
    done_header_subtitle_for_packages, fail_retry_label, has_completed_gnome_extensions,
    history_subtitle, idle_chrome, now_playing_subtitle, now_playing_title, pipeline_stage,
    quiet_ui, ready_banner_title, reboot_card_chrome, run_heading, running_progress_captions,
    selection_summary_text, source_summary_line, window_header, HeaderView, PipelineStage,
    QuietInput, RebootCardStyle, AUTH_DESCRIPTION, GNOME_EXT_RELOGIN_NOTE,
};
use fedora_updater::privilege::dnf_daemon_is_running;
use fedora_updater::state::{AppState, Phase, RunningState};

use super::super::{queue_list, rows, sidebar};
use super::dispatch::sync_console_drawer;
use super::monitors::stop_reboot_monitor;
use super::widgets::{build_apply_mode_menu, ApplyMenuKind, Widgets};

pub(super) fn is_compact_viewport(w: &Widgets) -> bool {
    w.compact.get() || w.narrow.get()
}

fn effective_sidebar_collapsed(w: &Widgets) -> bool {
    is_compact_viewport(w) || !w.sidebar_open.get()
}

pub(super) fn sync_shell_layout(w: &Widgets) {
    let compact = is_compact_viewport(w);
    let collapsed = compact || !w.sidebar_open.get();
    w.split_view.set_collapsed(collapsed);
    if !compact {
        w.split_view.set_show_content(true);
    }

    let toggle_active = if collapsed {
        !w.split_view.shows_content()
    } else {
        true
    };
    w.ignore_sidebar_toggle.set(true);
    w.sidebar_toggle.set_active(toggle_active);
    w.ignore_sidebar_toggle.set(false);
    w.sidebar_toggle.set_tooltip_text(Some(if toggle_active {
        "Hide Sidebar (F9)"
    } else {
        "Show Sidebar (F9)"
    }));
    w.sidebar_close_btn
        .set_visible(collapsed && !w.split_view.shows_content());
    w.inspector_split.set_collapsed(compact);

    sync_release_upgrade_cards(w);
}

pub(super) fn can_selective_apply(
    packages: &[Package],
    native_dnf: bool,
    native_fwupd: bool,
) -> bool {
    let has_selective = packages
        .iter()
        .any(|pkg| pkg.source.supports_selective_apply());
    has_selective
        && packages.iter().all(|pkg| match pkg.source {
            UpdateSource::Dnf => native_dnf,
            UpdateSource::RpmOstree => true,
            UpdateSource::Firmware => native_fwupd,
            UpdateSource::FlatpakUser
            | UpdateSource::FlatpakSystem
            | UpdateSource::GnomeExtensions
            | UpdateSource::Homebrew
            | UpdateSource::Rustup
            | UpdateSource::Mise
            | UpdateSource::Distrobox
            | UpdateSource::Toolbx
            | UpdateSource::CustomHook => pkg.source.supports_selective_apply(),
        })
}

pub(super) fn sync_sidebar_categories(w: &Widgets, state: &AppState) {
    let ostree = w.ostree_booted.get();
    w.sidebar.set_ostree_mode(ostree);
    w.activity_log.set_ostree_mode(ostree);
    let cfg = w.prefs.borrow().source_config();
    let availability = w.source_availability.borrow();
    let categories: BTreeSet<SourceCategory> = UpdateSource::ALL
        .iter()
        .copied()
        .filter(|src| {
            if !src.is_applicable_for_host(ostree) {
                return false;
            }
            let installed = availability
                .get(src.pref_key())
                .is_none_or(|info| info.installed);
            let has_packages = state.packages().iter().any(|p| p.source == *src);
            has_packages || (installed && cfg.is_enabled(*src))
        })
        .map(UpdateSource::category)
        .collect();
    drop(availability);

    let prev_filter = w.source_filter.get();
    w.sidebar.set_available_categories(categories);
    w.sidebar.paint(state);
    let next_filter = w.sidebar.selected_source_filter();
    if next_filter != prev_filter {
        apply_source_filter(w, next_filter, state.packages().len());
    }
}

pub(super) fn close_inspector(w: &Widgets) {
    *w.inspected_id.borrow_mut() = None;
    if w.inspector_split.shows_sidebar() {
        w.inspector_split.set_show_sidebar(false);
    }
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.clear_selection();
    }
}

pub(super) fn open_or_toggle_inspector(w: &Widgets, pkg: Package) {
    if w.inspected_id.borrow().as_deref() == Some(pkg.id.as_str())
        && w.inspector_split.shows_sidebar()
    {
        close_inspector(w);
        return;
    }
    *w.inspected_id.borrow_mut() = Some(pkg.id.clone());
    w.inspector.paint(&pkg);
    w.inspector_split.set_show_sidebar(true);
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.select_by_id(&pkg.id);
    }
}

pub(super) fn sync_inspector_from_packages(
    w: &Widgets,
    packages: &[Package],
    active_queue: &queue_list::QueueList,
) {
    let inspected = w.inspected_id.borrow().clone();
    let Some(id) = inspected else {
        return;
    };
    if let Some(pkg) = packages.iter().find(|p| p.id == id) {
        w.inspector.paint(pkg);
        active_queue.select_by_id(&id);
    } else {
        close_inspector(w);
    }
}

pub(super) fn apply_source_filter(
    w: &Widgets,
    filter: sidebar::SourceFilter,
    package_count: usize,
) {
    w.source_filter.set(filter);
    w.sidebar.select_source(filter);
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.set_source_filter(filter);
    }
    update_ready_filter_chrome(w, package_count);
}

pub(super) fn reset_filters(w: &Widgets, package_count: usize) {
    if !w.ready_search.text().is_empty() {
        w.ready_search.set_text("");
    }
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.set_query("");
    }
    apply_source_filter(w, sidebar::SourceFilter::All, package_count);
}

pub(super) fn update_ready_filter_chrome(w: &Widgets, total_packages: usize) {
    let has_packages = total_packages > 0;
    w.ready_filter_clamp.set_visible(has_packages);
    w.ready_list_stack.set_visible(has_packages);
    if !has_packages {
        w.ready_filter_status.set_visible(false);
        w.ready_clear_filter.set_visible(false);
        return;
    }

    let matched = w.ready_queue.filtered_count() as usize;
    let query_active = !w.ready_search.text().trim().is_empty();
    let source_active = w.source_filter.get() != sidebar::SourceFilter::All;
    let filtered = query_active || source_active;
    if filtered {
        w.ready_filter_status
            .set_label(&format!("{matched} of {total_packages}"));
        w.ready_filter_status.set_visible(true);
        w.ready_clear_filter.set_visible(true);
    } else {
        w.ready_filter_status.set_visible(false);
        w.ready_clear_filter.set_visible(false);
    }

    w.ready_list_stack
        .set_visible_child_name(if matched > 0 { "list" } else { "empty-filter" });
}

pub(super) fn sync_apply_mode_action_state(w: &Widgets, mode: ApplyMode, canonical: &str) {
    w.apply_mode.set(mode);
    if let Some(action) = w
        .window
        .lookup_action("apply-mode")
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_state(&canonical.to_variant());
    }
}

pub(super) fn update_ready_selection_chrome(w: &Widgets) {
    let target_kind = if w.ready_ostree_only.get() {
        ApplyMenuKind::OstreeOnly
    } else if w.ready_has_ostree.get() && !w.ready_has_dnf.get() {
        ApplyMenuKind::MixedWithOstree
    } else if w.ready_has_dnf.get() && !w.native_dnf_available.get() {
        ApplyMenuKind::StandardCliDnf
    } else {
        ApplyMenuKind::Standard
    };
    if w.apply_menu_kind.get() != target_kind {
        w.apply_menu_kind.set(target_kind);
        w.ready_split_update
            .set_menu_model(Some(&build_apply_mode_menu(target_kind)));
    }

    match target_kind {
        ApplyMenuKind::OstreeOnly | ApplyMenuKind::StandardCliDnf => {
            if matches!(
                w.apply_mode.get(),
                ApplyMode::OfflineOnReboot | ApplyMode::DownloadOnly
            ) {
                sync_apply_mode_action_state(w, ApplyMode::Live, "live");
            }
        }
        ApplyMenuKind::MixedWithOstree => {
            if w.apply_mode.get() == ApplyMode::OfflineOnReboot {
                sync_apply_mode_action_state(w, ApplyMode::Live, "live");
            }
        }
        ApplyMenuKind::Standard => {}
    }

    if w.ready_ostree_only.get() {
        w.ready_selection_bar.set_visible(false);
        w.ready_update.set_visible(false);
        w.ready_split_update.set_visible(true);
        w.ready_split_update.set_sensitive(true);
        let label = if w.apply_mode.get() == ApplyMode::LiveAndReboot {
            "Update & Restart"
        } else {
            "Stage System Update"
        };
        w.ready_split_update.set_label(label);
        return;
    }

    if !w.ready_queue.is_selectable() {
        if matches!(
            w.apply_mode.get(),
            ApplyMode::OfflineOnReboot | ApplyMode::DownloadOnly
        ) {
            sync_apply_mode_action_state(w, ApplyMode::Live, "live");
        }
        w.ready_selection_bar.set_visible(false);
        w.ready_split_update.set_visible(false);
        w.ready_update.set_visible(true);
        return;
    }
    let (selected, total, bytes) = w.ready_queue.selection_stats();
    let has_packages = total > 0;
    w.ready_selection_bar.set_visible(has_packages);
    w.ready_update.set_visible(false);
    w.ready_split_update.set_visible(true);
    w.ready_split_update.set_sensitive(selected > 0);
    w.ready_split_update
        .set_label(&apply_cta_label(w.apply_mode.get(), selected, total, bytes));
    w.ready_selection_summary
        .set_text(&selection_summary_text(selected, total, bytes));

    w.ignore_select_all.set(true);
    w.ready_select_all
        .set_inconsistent(selected > 0 && selected < total);
    w.ready_select_all
        .set_active(total > 0 && selected == total);
    w.ignore_select_all.set(false);
}

pub(super) fn paint_activity_log_chrome(w: &Widgets, matched: usize, total: usize) {
    let sub = activity_log_subtitle(matched, total);
    w.detail_toolbar.set_top_bar_style(ToolbarStyle::Raised);
    w.detail_toolbar.set_bottom_bar_style(ToolbarStyle::Flat);
    w.back_to_updates_btn.set_visible(true);
    w.header_refresh.set_visible(false);
    w.run_stop.set_visible(false);
    sync_console_drawer(w, false);
    paint_header(w, HeaderView::ActivityLog { subtitle: &sub });
}

pub(super) fn paint_history_chrome(w: &Widgets, matched: usize, total: usize) {
    let sub = history_subtitle(matched, total);
    w.detail_toolbar.set_top_bar_style(ToolbarStyle::Raised);
    w.detail_toolbar.set_bottom_bar_style(ToolbarStyle::Flat);
    w.back_to_updates_btn.set_visible(true);
    w.header_refresh.set_visible(false);
    w.run_stop.set_visible(false);
    sync_console_drawer(w, false);
    paint_header(w, HeaderView::History { subtitle: &sub });
}

pub(super) fn switch_detail_view(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    w: &Widgets,
    view: DetailView,
) {
    w.detail_view.set(view);
    w.sidebar.select_view(view);
    match view {
        DetailView::ActivityLog => {
            close_inspector(w);
            w.detail_view_stack.set_visible_child_name("activity-log");
            let (matched, total) = w.activity_log.sync_full(&console.borrow());
            paint_activity_log_chrome(w, matched, total);
        }
        DetailView::History => {
            close_inspector(w);
            w.detail_view_stack.set_visible_child_name("history");
            let (matched, total) = w.history_view.counts();
            paint_history_chrome(w, matched, total);
        }
        DetailView::Updates => {
            w.detail_view_stack.set_visible_child_name("updates");
            render(&state.borrow(), &console.borrow(), w);
        }
    }
}

fn paint_header(w: &Widgets, view: HeaderView<'_>) {
    let full = window_header(view, false);
    *w.header_subtitle.borrow_mut() = full.subtitle;
    w.window_title.set_title(&full.title);
    apply_header_subtitle(w);
}

pub(super) fn apply_header_subtitle(w: &Widgets) {
    let subtitle = if w.narrow.get() {
        String::new()
    } else {
        w.header_subtitle.borrow().clone()
    };
    w.window_title.set_subtitle(&subtitle);
}

fn paint_stop_button(button: &Button, pass: RunPass) {
    if pass == RunPass::Apply {
        button.set_label("Stop…");
        button.add_css_class("destructive-action");
    } else {
        button.set_label("Stop");
        button.remove_css_class("destructive-action");
    }
}

fn paint_source_badge(label: &Label, package: Option<&Package>) {
    label.remove_css_class("package-badge");
    for cls in UpdateSource::ALL_CSS_CLASSES {
        label.remove_css_class(cls);
    }
    if let Some(package) = package {
        label.set_label(package.source.badge());
        label.add_css_class("package-badge");
        label.add_css_class(package.source.css_class());
        label.set_visible(true);
    } else {
        label.set_visible(false);
    }
}

fn current_package<'a>(
    packages: &'a [Package],
    active_index: Option<usize>,
    current_name: Option<&str>,
) -> Option<&'a Package> {
    if let Some(package) = active_index.and_then(|index| packages.get(index)) {
        if !package.status.is_done() {
            return Some(package);
        }
    }
    let name = current_name
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    packages
        .iter()
        .find(|package| package.name == name && !package.status.is_done())
}

fn finished_row(package: &Package) -> libadwaita::ActionRow {
    rows::finished_row(package, true)
}

fn clear_running_lists(w: &Widgets) {
    w.sidebar.reset_throughput();
    if w.run_queue.total_count() == 0 && w.run_completed_rows.borrow().is_empty() {
        return;
    }
    w.run_queue.sync(&[], None, None);
    w.run_list_slot.set_visible(true);
    w.run_list_scroll.set_visible(true);
    w.ignore_expand.set(true);
    rows::refill_expander(&w.run_completed, &w.run_completed_rows, std::iter::empty());
    w.run_completed_keys.borrow_mut().clear();
    w.run_completed_user_open.set(false);
    w.run_completed.set_expanded(false);
    w.run_completed_group.set_visible(false);
    w.ignore_expand.set(false);
}

fn quiet_secs(w: &Widgets) -> u64 {
    match w.last_output.get() {
        Some(at) => at.elapsed().as_secs(),
        None => {
            w.last_output.set(Some(Instant::now()));
            0
        }
    }
}

fn console_preview_line(last_line: &str) -> &str {
    if last_line.is_empty() {
        "Starting…"
    } else {
        last_line
    }
}

fn paint_stage_breadcrumbs(w: &Widgets, active: PipelineStage) {
    let crumbs = [
        (&w.stage_download, PipelineStage::Download),
        (&w.stage_prepare, PipelineStage::Prepare),
        (&w.stage_install, PipelineStage::Install),
        (&w.stage_verify, PipelineStage::Verify),
    ];
    for (label, stage) in crumbs {
        label.remove_css_class("done");
        label.remove_css_class("active");
        if stage < active {
            label.add_css_class("done");
            label.set_text(stage.done_label());
        } else if stage == active {
            label.add_css_class("active");
            label.set_text(stage.label());
        } else {
            label.set_text(stage.label());
        }
    }
}

fn paint_now_playing_status(
    w: &Widgets,
    show_spinner: bool,
    running: &RunningState,
    playing: Option<&Package>,
) {
    for cls in ["accent", "success", "error"] {
        w.now_playing_status_icon.remove_css_class(cls);
    }
    let active_failed = running
        .active_index
        .and_then(|i| running.packages.get(i))
        .is_some_and(|p| p.status == PackageStatus::Failed);
    if active_failed || playing.is_some_and(|p| p.status == PackageStatus::Failed) {
        w.now_playing_status_icon
            .set_icon_name(Some("dialog-error-symbolic"));
        w.now_playing_status_icon.add_css_class("error");
        w.now_playing_status_stack.set_visible_child_name("status");
    } else if show_spinner || running.work_progress.is_none() {
        w.now_playing_status_stack.set_visible_child_name("spinner");
    } else if running.work_progress.is_some_and(|frac| frac >= 0.999) {
        w.now_playing_status_icon
            .set_icon_name(Some("object-select-symbolic"));
        w.now_playing_status_icon.add_css_class("success");
        w.now_playing_status_stack.set_visible_child_name("status");
    } else if running.pass == RunPass::Download {
        w.now_playing_status_icon
            .set_icon_name(Some("folder-download-symbolic"));
        w.now_playing_status_icon.add_css_class("accent");
        w.now_playing_status_stack.set_visible_child_name("status");
    } else {
        w.now_playing_status_icon
            .set_icon_name(Some("software-update-available-symbolic"));
        w.now_playing_status_icon.add_css_class("accent");
        w.now_playing_status_stack.set_visible_child_name("status");
    }
}

/// Footnote, spinner, sidebar telemetry, and stall banner for a quiet run.
fn paint_quiet_chrome(running: &RunningState, caption: &str, elapsed: u64, w: &Widgets) {
    let secs = quiet_secs(w);
    let watching_dnf = running.current_source == Some(UpdateSource::Dnf);
    let cache_note = if secs >= 5 && watching_dnf && !running.is_applying() {
        dnf::poll_cache_growth(
            std::path::Path::new(dnf::DNF_CACHE_ROOT),
            &mut w.cache_cursor.borrow_mut(),
        )
        .map(|growth| cache_activity_note(&growth.package, growth.bytes, growth.rising))
    } else {
        None
    };
    paint_quiet_chrome_with(
        running,
        caption,
        elapsed,
        secs,
        w,
        cache_note.as_deref(),
        dnf_daemon_is_running(),
    );
}

pub(super) fn paint_quiet_chrome_with(
    running: &RunningState,
    caption: &str,
    elapsed: u64,
    secs: u64,
    w: &Widgets,
    cache_note: Option<&str>,
    daemon_running: bool,
) {
    let at_full = running.work_progress.is_some_and(|frac| frac >= 0.999);
    let watching_dnf = running.current_source == Some(UpdateSource::Dnf);
    let watching_ostree = running.current_source == Some(UpdateSource::RpmOstree);
    let quiet = quiet_ui(QuietInput {
        quiet_secs: secs,
        at_full_item: at_full,
        cache_note,
        watching_dnf,
        watching_ostree,
        daemon_running,
    });

    let mut foot = caption.to_string();
    if quiet.show_eta {
        if let Some(eta) = about_time_left(elapsed, running.overall_progress) {
            foot = format!("{eta} · {foot}");
        }
    }
    if let Some(note) = &quiet.footnote {
        foot = note.clone();
    }
    if w.detail_view.get() == DetailView::Updates {
        paint_header(
            w,
            HeaderView::Running {
                heading: &w.window_title.title(),
                footnote: &foot,
            },
        );
    }

    let playing = current_package(
        &running.packages,
        running.active_index,
        running.current_name.as_deref(),
    );
    paint_now_playing_status(w, quiet.show_spinner, running, playing);
    w.sidebar
        .paint_running_telemetry(elapsed, &quiet, running.overall_progress);

    if let Some(text) = quiet.banner.as_deref() {
        w.run_stall.set_title(text);
        w.run_stall.set_revealed(true);
    } else {
        w.run_stall.set_revealed(false);
    }
}

pub(super) fn refresh_quiet_chrome(state: &Rc<RefCell<AppState>>, w: &Rc<Widgets>) {
    let s = state.borrow();
    let Phase::Running(running) = &s.phase else {
        w.run_stall.set_revealed(false);
        return;
    };
    let elapsed = s
        .stopwatch
        .as_ref()
        .map(|sw| sw.elapsed_secs())
        .unwrap_or(0);
    let (done, total) = running.done_and_total();
    let (caption, _) = running_progress_captions(running.current_source, done, total, running.pass);
    paint_quiet_chrome(running, &caption, elapsed, w);
}

fn render_running(running: &RunningState, elapsed: u64, last_console: &str, w: &Widgets) {
    w.stack.set_visible_child_name("running");
    w.run_stop.set_visible(true);
    paint_stop_button(&w.run_stop, running.pass);
    w.window_title
        .set_title(run_heading(&running.phase_label, running.pass));
    w.console_line.set_text(console_preview_line(last_console));
    paint_stage_breadcrumbs(w, pipeline_stage(&running.phase_label, running.pass));
    let (done, total) = running.done_and_total();
    let (caption, meta) =
        running_progress_captions(running.current_source, done, total, running.pass);
    w.run_progress.set_fraction(running.overall_progress);
    w.run_progress_meta.set_text(&meta);
    w.run_progress_pct
        .set_text(&format!("{:.0}%", running.overall_progress * 100.0));

    let packages = &running.packages;
    let current_name = running.current_name.as_deref();
    let title = now_playing_title(
        packages,
        running.active_index,
        current_name,
        &running.phase_label,
    );
    let subtitle = now_playing_subtitle(&title, &running.phase_label, running.current_source);
    w.now_playing_title.set_text(&title);
    w.now_playing_subtitle.set_text(if subtitle.is_empty() {
        "Working"
    } else {
        &subtitle
    });
    w.now_playing_subtitle.set_visible(true);
    let playing = current_package(packages, running.active_index, current_name);
    paint_source_badge(&w.now_playing_badge, playing);
    if let Some(size) = playing.and_then(Package::size_label) {
        w.now_playing_size.set_text(&size);
        w.now_playing_size.set_visible(true);
    } else {
        w.now_playing_size.set_visible(false);
    }
    w.progress_ring.set_progress(running.work_progress, false);

    let remaining: Vec<Package> = packages
        .iter()
        .filter(|p| !p.status.is_done())
        .cloned()
        .collect();
    let active_id = running
        .active_index
        .and_then(|i| packages.get(i))
        .filter(|cur| !cur.status.is_done())
        .map(|cur| cur.id.as_str());
    w.run_queue
        .sync(&remaining, active_id, running.work_progress);
    w.run_list_slot.set_visible(!remaining.is_empty());

    let completed: Vec<&Package> = packages.iter().filter(|p| p.status.is_done()).collect();
    let completed_keys: Vec<String> = completed.iter().map(|p| p.id.clone()).collect();
    w.ignore_expand.set(true);
    let failed = completed
        .iter()
        .filter(|p| p.status == PackageStatus::Failed)
        .count();
    w.run_completed.set_title(&if failed > 0 {
        format!("{} finished · {failed} failed", completed.len())
    } else {
        format!("{} completed", completed.len())
    });
    if completed_keys != *w.run_completed_keys.borrow() {
        let prev = w.run_completed_keys.borrow().clone();
        if !prev.is_empty() && completed_keys.starts_with(&prev) {
            rows::append_expander(
                &w.run_completed,
                &w.run_completed_rows,
                completed[prev.len()..].iter().copied().map(finished_row),
            );
        } else {
            rows::refill_expander(
                &w.run_completed,
                &w.run_completed_rows,
                completed.iter().copied().map(finished_row),
            );
        }
        *w.run_completed_keys.borrow_mut() = completed_keys;
    }
    let has_completed = !completed.is_empty();
    w.run_completed.set_enable_expansion(has_completed);
    w.run_completed
        .set_expanded(w.run_completed_user_open.get() && has_completed);
    w.run_completed_group.set_visible(has_completed);
    w.run_list_scroll
        .set_visible(!remaining.is_empty() || has_completed);
    w.ignore_expand.set(false);

    sync_inspector_from_packages(w, packages, &w.run_queue);
    paint_quiet_chrome(running, &caption, elapsed, w);
}

fn arm_idle_check_focus(w: &Widgets) {
    w.focus_idle_check.set(true);
    w.window.set_default_widget(Some(&w.idle_btn));
    w.idle_btn.grab_focus();
}

fn clear_idle_check_focus(w: &Widgets) {
    w.focus_idle_check.set(false);
    if w.window.default_widget().as_ref() == Some(w.idle_btn.upcast_ref()) {
        w.window.set_default_widget(None::<&gtk::Widget>);
    }
}

pub(super) fn sync_release_upgrade_cards(w: &Widgets) {
    let version = w.release_upgrade_version.get();
    let days = w.release_upgrade_days.get();
    let collapsed = effective_sidebar_collapsed(w);
    let sidebar_visible = version.is_some() && w.sidebar_upgrade_allowed.get() && !collapsed;
    w.sidebar.paint_upgrade(version, days, sidebar_visible);

    let slot = if version.is_some() && collapsed {
        w.inline_upgrade_slot.get()
    } else {
        sidebar::InlineUpgradeSlot::None
    };

    w.idle_upgrade
        .paint(version, days, slot == sidebar::InlineUpgradeSlot::Idle);
    w.idle_upgrade_slot
        .set_visible(w.idle_upgrade.root().get_visible());

    w.ready_upgrade
        .paint(version, days, slot == sidebar::InlineUpgradeSlot::Ready);
    w.ready_upgrade_slot
        .set_visible(w.ready_upgrade.root().get_visible());

    w.done_upgrade
        .paint(version, days, slot == sidebar::InlineUpgradeSlot::Done);
    w.done_upgrade_slot
        .set_visible(w.done_upgrade.root().get_visible());
}

pub(super) fn paint_release_upgrade(w: &Widgets, version: Option<u32>, days: Option<u32>) {
    w.release_upgrade_version.set(version);
    w.release_upgrade_days.set(days);
    sync_release_upgrade_cards(w);
}

pub(super) fn sync_cleanup_cards(w: &Widgets, state: &AppState) {
    let plan = w.cleanup_plan.borrow();
    let running = w.cleanup_running.get();
    let on_idle_current = matches!(state.phase, Phase::Idle(IdleScreen::Current { .. }));
    let on_done = matches!(state.phase, Phase::Done { .. });

    w.idle_cleanup
        .paint(plan.as_ref(), running, on_idle_current);
    w.idle_cleanup_slot
        .set_visible(w.idle_cleanup.root().get_visible());

    w.done_cleanup.paint(plan.as_ref(), running, on_done);
    w.done_cleanup_slot
        .set_visible(w.done_cleanup.root().get_visible());
}

fn toolbar_styles_for_phase(phase: &Phase) -> (ToolbarStyle, ToolbarStyle) {
    match phase {
        Phase::Idle(_) | Phase::Authenticating { .. } | Phase::Failed { .. } => {
            (ToolbarStyle::Flat, ToolbarStyle::Flat)
        }
        Phase::Checking { .. } | Phase::Ready { .. } | Phase::Running(_) | Phase::Done { .. } => {
            (ToolbarStyle::Raised, ToolbarStyle::Raised)
        }
    }
}

pub(super) fn render(state: &AppState, console: &ConsoleBuffer, w: &Widgets) {
    w.run_stall.set_revealed(false);
    clear_idle_check_focus(w);
    let (top_style, bottom_style) = toolbar_styles_for_phase(&state.phase);
    w.detail_toolbar.set_top_bar_style(top_style);
    w.detail_toolbar.set_bottom_bar_style(bottom_style);
    w.sidebar_upgrade_allowed
        .set(sidebar::release_upgrade_allowed_in_sidebar(&state.phase));
    w.inline_upgrade_slot
        .set(sidebar::release_upgrade_inline_slot(&state.phase));
    paint_release_upgrade(w, state.release_upgrade, state.release_age_days);
    sync_cleanup_cards(w, state);
    w.sidebar.paint(state);
    sync_console_drawer(
        w,
        w.detail_view.get() == DetailView::Updates
            && matches!(state.phase, Phase::Checking { .. } | Phase::Running(_)),
    );
    if !matches!(state.phase, Phase::Running(_)) {
        w.progress_ring.set_progress(None, false);
    }
    let keep_reboot_monitor = match &state.phase {
        Phase::Done { needs_reboot, .. } => {
            *needs_reboot || w.reboot_monitor.borrow().auto_reboot_requested
        }
        _ => false,
    };
    if !keep_reboot_monitor {
        stop_reboot_monitor(w);
    }
    let elapsed = state
        .stopwatch
        .as_ref()
        .map(|sw| sw.elapsed_secs())
        .unwrap_or(0);

    w.header_refresh
        .set_visible(matches!(state.phase, Phase::Ready { .. }));
    w.run_stop
        .set_visible(matches!(state.phase, Phase::Running(_)));

    match &state.phase {
        Phase::Idle(screen) => {
            clear_running_lists(w);
            close_inspector(w);
            w.stack
                .set_visible_child_full("idle", gtk::StackTransitionType::None);
            let chrome = idle_chrome(screen);
            w.idle_page.set_title(chrome.title);
            w.idle_page.set_icon_name(Some(chrome.icon));
            w.idle_btn.set_label(chrome.button);
            if chrome.suggested {
                w.idle_btn.add_css_class("suggested-action");
            } else {
                w.idle_btn.remove_css_class("suggested-action");
            }
            if chrome.pill {
                w.idle_btn.add_css_class("pill");
            } else {
                w.idle_btn.remove_css_class("pill");
            }
            if chrome.flat {
                w.idle_btn.add_css_class("flat");
            } else {
                w.idle_btn.remove_css_class("flat");
            }
            w.idle_page.set_description(chrome.description.as_deref());
            w.idle_log.set_visible(chrome.show_view_log);
            paint_header(w, HeaderView::Idle);
            if matches!(screen, IdleScreen::Fresh) && w.detail_view.get() == DetailView::Updates {
                arm_idle_check_focus(w);
            }
        }
        Phase::Authenticating { purpose, .. } => {
            close_inspector(w);
            w.stack.set_visible_child_name("auth");
            w.auth_page.set_title("Authentication Required");
            w.auth_page.set_description(Some(AUTH_DESCRIPTION));
            paint_header(w, HeaderView::Authenticating(*purpose));
        }
        Phase::Checking {
            packages_so_far,
            checked_sources,
            ..
        } => {
            w.stack.set_visible_child_name("checking");
            w.console_line
                .set_text(console_preview_line(console.last_line()));
            let availability = w.source_availability.borrow();
            let ostree = w.ostree_booted.get();
            let enabled_sources: Vec<UpdateSource> = w
                .prefs
                .borrow()
                .source_config()
                .enabled_sources_for_host(ostree)
                .into_iter()
                .filter(|src| {
                    *src == UpdateSource::CustomHook
                        || src.installed_by_default_for_host(ostree)
                        || availability
                            .get(src.pref_key())
                            .is_some_and(|info| info.installed)
                        || checked_sources.contains(src)
                })
                .collect();
            drop(availability);
            let (frac, groups_done, groups_total, status) =
                check_progress_for_sources(checked_sources, &enabled_sources);
            let eta = about_time_left(elapsed, frac);
            let foot = checking_footnote_of(groups_done, groups_total, eta.as_deref());
            paint_header(w, HeaderView::Checking { footnote: &foot });
            w.check_progress.set_fraction(frac);
            w.check_progress_meta.set_text(&status);
            w.check_progress_pct
                .set_text(&format!("{:.0}%", frac * 100.0));
            let found = !packages_so_far.is_empty();
            w.check_list_header_clamp.set_visible(found);
            w.check_list_scroll.set_visible(found);
            w.check_queue.sync(packages_so_far, None, None);
            sync_inspector_from_packages(w, packages_so_far, &w.check_queue);
        }
        Phase::Ready {
            packages,
            soft_errors,
        } => {
            w.stack.set_visible_child_name("ready");
            let summary = source_summary_line(packages);
            paint_header(
                w,
                HeaderView::Ready {
                    count: packages.len(),
                    summary: &summary,
                },
            );

            if let Some(title) = ready_banner_title(soft_errors) {
                w.ready_banner.set_title(&title);
                w.ready_banner.set_button_label(Some("View Log"));
                w.ready_banner.set_revealed(true);
            } else {
                w.ready_banner.set_revealed(false);
            }
            w.ready_has_ostree
                .set(packages.iter().any(|p| p.source == UpdateSource::RpmOstree));
            w.ready_has_dnf
                .set(packages.iter().any(|p| p.source == UpdateSource::Dnf));
            w.ready_ostree_only.set(
                !packages.is_empty()
                    && packages.iter().all(|p| p.source == UpdateSource::RpmOstree),
            );
            w.ready_update.set_sensitive(!packages.is_empty());
            let selective = can_selective_apply(
                packages,
                w.native_dnf_available.get(),
                w.native_fwupd_available.get(),
            );
            w.ready_queue.set_selectable(selective);
            w.ready_queue.sync(packages, None, None);
            update_ready_filter_chrome(w, packages.len());
            update_ready_selection_chrome(w);
            sync_inspector_from_packages(w, packages, &w.ready_queue);
        }
        Phase::Running(running) => {
            render_running(running, elapsed, console.last_line(), w);
        }
        Phase::Done {
            packages,
            duration,
            needs_reboot,
            failed,
            failure_reasons,
        } => {
            clear_running_lists(w);
            w.stack
                .set_visible_child_full("done", gtk::StackTransitionType::None);
            w.stack.queue_allocate();
            let upgraded = packages
                .iter()
                .filter(|p| p.status == PackageStatus::Completed)
                .count();
            let has_problems = *failed > 0 || !failure_reasons.is_empty();
            let subtitle = done_header_subtitle_for_packages(*failed, upgraded, packages, duration);
            paint_header(
                w,
                HeaderView::Done {
                    failed: has_problems,
                    subtitle: &subtitle,
                },
            );
            if has_problems {
                let mut parts = if failure_reasons.is_empty() {
                    if *failed == 1 {
                        vec!["1 update failed".to_string()]
                    } else {
                        vec![format!("{failed} updates failed")]
                    }
                } else {
                    failure_reasons.clone()
                };
                if !*needs_reboot && has_completed_gnome_extensions(packages) {
                    parts.push(GNOME_EXT_RELOGIN_NOTE.to_string());
                }
                let msg = parts.join(" · ");
                w.done_problem_banner.set_title(&msg);
                w.done_problem_banner.set_revealed(true);
            } else {
                w.done_problem_banner.set_revealed(false);
            }
            w.done_summary_detail
                .set_text(&done_clean_summary_for_packages(
                    upgraded, packages, duration,
                ));
            let monitor = w.reboot_monitor.borrow().clone();
            let show_reboot_card = monitor.should_show_card(*needs_reboot);
            w.done_summary_clamp
                .set_visible(!show_reboot_card && !has_problems);
            let reboot_chrome = reboot_card_chrome(packages, &monitor);
            match reboot_chrome.style {
                RebootCardStyle::Amber => {
                    w.done_reboot_card.remove_css_class("reboot-card-ready");
                    w.done_reboot_card.add_css_class("reboot-card");
                }
                RebootCardStyle::Ready => {
                    w.done_reboot_card.remove_css_class("reboot-card");
                    w.done_reboot_card.add_css_class("reboot-card-ready");
                }
            }
            w.done_reboot_leading_stack
                .set_visible_child_name(if reboot_chrome.show_spinner {
                    "spinner"
                } else {
                    "icon"
                });
            w.done_reboot_icon
                .set_icon_name(Some(reboot_chrome.icon_name));
            w.done_reboot_icon.remove_css_class("warning");
            w.done_reboot_icon.remove_css_class("success");
            w.done_reboot_icon
                .add_css_class(reboot_chrome.icon_css_class);
            w.done_reboot_title.set_text(reboot_chrome.title);
            w.done_reboot_detail.set_text(&reboot_chrome.detail);
            w.done_reboot_cancel_btn
                .set_visible(reboot_chrome.show_cancel_auto);
            w.done_reboot_btn.set_visible(reboot_chrome.reboot_visible);
            w.done_reboot_btn
                .set_sensitive(reboot_chrome.reboot_sensitive);
            w.done_reboot_clamp.set_visible(show_reboot_card);

            w.done_retry_btn.set_visible(has_problems);
            w.done_reboot_btn.remove_css_class("suggested-action");
            w.done_retry_btn.remove_css_class("suggested-action");
            w.done_btn.remove_css_class("suggested-action");
            w.done_btn.remove_css_class("pill");
            if show_reboot_card {
                if reboot_chrome.reboot_suggested {
                    w.done_reboot_btn.add_css_class("suggested-action");
                }
            } else if has_problems {
                w.done_retry_btn.add_css_class("suggested-action");
            } else {
                w.done_btn.add_css_class("suggested-action");
            }
            w.done_installed_heading
                .set_text(if *failed > 0 { "Finished" } else { "Installed" });
            w.done_installed_header_clamp
                .set_visible(!packages.is_empty());
            let mut listed: Vec<Package> = packages.to_vec();
            listed.sort_by_key(|package| match package.status {
                PackageStatus::Failed => 0,
                PackageStatus::Completed => 1,
                _ => 2,
            });
            w.done_queue.sync(&listed, None, None);
            w.done_installed_scroll.set_visible(!packages.is_empty());
            sync_inspector_from_packages(w, packages, &w.done_queue);
        }
        Phase::Failed {
            title,
            detail,
            retry,
        } => {
            clear_running_lists(w);
            close_inspector(w);
            w.stack
                .set_visible_child_full("failed", gtk::StackTransitionType::None);
            paint_header(w, HeaderView::Failed);
            w.fail_page.set_title(title);
            w.fail_page.set_description(Some(detail));
            w.fail_retry.set_label(fail_retry_label(*retry));
        }
    }

    match w.detail_view.get() {
        DetailView::ActivityLog => {
            w.detail_view_stack.set_visible_child_name("activity-log");
            let (matched, total) = w.activity_log.sync_full(console);
            paint_activity_log_chrome(w, matched, total);
        }
        DetailView::History => {
            w.detail_view_stack.set_visible_child_name("history");
            let (matched, total) = w.history_view.counts();
            paint_history_chrome(w, matched, total);
        }
        DetailView::Updates => {
            w.back_to_updates_btn.set_visible(false);
            w.detail_view_stack.set_visible_child_name("updates");
        }
    }
}
