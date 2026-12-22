//! Main application window — thin view over the pure state machine.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{Builder, Button, Label, ProgressBar, Stack, TextView, ToggleButton};
use libadwaita::prelude::*;
use libadwaita::{
    Application, ApplicationWindow, Banner, BottomSheet, Breakpoint, ExpanderRow,
    NavigationSplitView, PreferencesGroup, StatusPage, StyleManager, Toast, ToastOverlay,
    ToolbarStyle, ToolbarView, WindowTitle,
};

use fedora_updater::backend::cleanup::{CleanupPlan, CleanupSource};
use fedora_updater::backend::hooks::CustomHook;
use fedora_updater::backend::logind::{RebootProbe, RebootWatcherHandle};
use fedora_updater::backend::{dnf, dnf_dbus, fwupd_dbus, gnome_extensions, logind, rpm_ostree};
use fedora_updater::console::ConsoleBuffer;
use fedora_updater::model::{
    format_bytes, ApplyMode, AuthPurpose, DetailView, IdleScreen, Package, PackageStatus,
    RetryAction, RunPass, SourceCategory, UpdateSource,
};
use fedora_updater::orchestrator::{
    apply_skips_helper_auth_ui_with_partial, cancel_background_work, check_requires_helper_auth,
    default_source_availability, default_source_availability_for_host, discover_cleanup,
    load_history_system, probe_source_availability_for_host, release_privileges,
    run_apply_all_with_options, run_check_with_config, run_cleanup,
    run_systemctl_reboot, session_started_event, CleanupRunOutcome, SourceAvailability,
    WorkCancel, WorkerMsg,
};
use fedora_updater::presenter::{
    about_time_left, activity_log_subtitle, apply_cta_label, cache_activity_note,
    check_progress_for_sources, checking_footnote_of, done_clean_summary_for_packages,
    done_header_subtitle_for_packages, fail_retry_label, format_issue_diagnostics,
    has_completed_gnome_extensions, history_subtitle, idle_chrome, now_playing_subtitle,
    now_playing_title, phase_completion_notification, phase_diagnostic_summary, pipeline_stage,
    quiet_ui, ready_banner_title, reboot_card_chrome, reboot_ready_notification, run_heading,
    running_progress_captions, selection_summary_text, source_summary_line, window_header,
    DesktopNotification, HeaderView, HostEnvironment, IssueDiagnostics, PipelineStage, QuietInput,
    RebootCardStyle, RebootMonitorState, AUTH_DESCRIPTION, COMPLETION_NOTIFICATION_ID,
    GNOME_EXT_RELOGIN_NOTE,
};
use fedora_updater::privilege::{
    dnf_daemon_is_running, kill_recorded_helper, kill_recorded_local_command,
};
use fedora_updater::state::{self, session_started_purpose, AppState, Event, Phase, RunningState};

use super::{
    activity_log, charts, dialogs, history, inspector, obj, preferences, prefs, preview,
    queue_list, rows, sidebar,
};

const WINDOW_UI: &str = include_str!(concat!(env!("OUT_DIR"), "/window.ui"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyMenuKind {
    Standard,
    StandardCliDnf,
    MixedWithOstree,
    OstreeOnly,
}

#[derive(Clone)]
struct CleanupCard {
    root: gtk::Box,
    title: Label,
    subtitle: Label,
    action: Button,
}

impl CleanupCard {
    fn new_inline() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("card");
        root.set_visible(false);

        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        inner.set_margin_top(12);
        inner.set_margin_bottom(12);
        inner.set_margin_start(16);
        inner.set_margin_end(16);

        let icon = gtk::Image::from_icon_name("user-trash-symbolic");
        icon.set_valign(gtk::Align::Center);
        icon.add_css_class("dimmed");

        let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
        copy.set_hexpand(true);
        copy.set_valign(gtk::Align::Center);

        let title = Label::builder()
            .label("")
            .xalign(0.0)
            .halign(gtk::Align::Start)
            .wrap(true)
            .css_classes(["heading"])
            .build();

        let subtitle = Label::builder()
            .label("")
            .xalign(0.0)
            .halign(gtk::Align::Start)
            .wrap(true)
            .css_classes(["dimmed", "caption"])
            .build();

        copy.append(&title);
        copy.append(&subtitle);

        let action = Button::builder()
            .label("Review & Clean…")
            .valign(gtk::Align::Center)
            .build();

        inner.append(&icon);
        inner.append(&copy);
        inner.append(&action);
        root.append(&inner);

        Self {
            root,
            title,
            subtitle,
            action,
        }
    }

    fn root(&self) -> &gtk::Box {
        &self.root
    }

    fn action(&self) -> &Button {
        &self.action
    }

    fn paint(&self, plan: Option<&CleanupPlan>, running: bool, show_on_page: bool) {
        if !show_on_page {
            self.root.set_visible(false);
            return;
        }
        if running {
            self.title.set_text("Removing unused items…");
            self.subtitle
                .set_text("Running local cleanup; live output streams in the Activity Log.");
            self.action.set_label("Cleaning…");
            self.action.set_sensitive(false);
            self.root.set_visible(true);
            return;
        }
        let Some(plan) = plan.filter(|p| !p.is_empty()) else {
            self.root.set_visible(false);
            return;
        };

        let mut sources = Vec::new();
        for src in [
            CleanupSource::FlatpakUser,
            CleanupSource::FlatpakSystem,
            CleanupSource::Homebrew,
        ] {
            if plan.items.iter().any(|item| item.source == src) {
                sources.push(src.label());
            }
        }
        self.title.set_text(&plan.summary_banner_title());
        self.subtitle
            .set_text(&format!("{} · Requires confirmation before removing", sources.join(", ")));
        self.action.set_label("Review & Clean…");
        self.action.set_sensitive(true);
        self.root.set_visible(true);
    }
}

fn append_apply_mode_item(section: &gio::Menu, label: &str, target: &str) {
    let item = gio::MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some("win.apply-mode"), Some(&target.to_variant()));
    section.append_item(&item);
}

fn build_apply_mode_menu(kind: ApplyMenuKind) -> gio::Menu {
    let section = gio::Menu::new();
    match kind {
        ApplyMenuKind::Standard => {
            append_apply_mode_item(&section, "Update All", "live");
            append_apply_mode_item(&section, "Update & Restart", "live-reboot");
            append_apply_mode_item(&section, "Prepare Offline Update", "offline");
            append_apply_mode_item(&section, "Download Only", "download-only");
        }
        ApplyMenuKind::StandardCliDnf => {
            append_apply_mode_item(&section, "Update All", "live");
            append_apply_mode_item(&section, "Update & Restart", "live-reboot");
        }
        ApplyMenuKind::MixedWithOstree => {
            append_apply_mode_item(&section, "Update All", "live");
            append_apply_mode_item(&section, "Update & Restart", "live-reboot");
            append_apply_mode_item(&section, "Download Only", "download-only");
        }
        ApplyMenuKind::OstreeOnly => {
            append_apply_mode_item(&section, "Stage System Update", "live");
            append_apply_mode_item(&section, "Update & Restart", "live-reboot");
        }
    }
    let menu = gio::Menu::new();
    menu.append_section(None, &section);
    menu
}

struct Widgets {
    window: ApplicationWindow,
    split_view: NavigationSplitView,
    detail_toolbar: ToolbarView,
    detail_view: Cell<DetailView>,
    detail_view_stack: Stack,
    back_to_updates_btn: Button,
    inspector_split: libadwaita::OverlaySplitView,
    inspector: inspector::PackageInspector,
    inspected_id: RefCell<Option<String>>,
    activity_log: activity_log::ActivityLogView,
    history_view: history::HistoryView,
    history_loaded: Cell<bool>,
    ostree_booted: Cell<bool>,
    native_dnf_available: Cell<bool>,
    native_fwupd_available: Cell<bool>,
    apply_mode: Cell<ApplyMode>,
    apply_menu_kind: Cell<ApplyMenuKind>,
    ready_has_ostree: Cell<bool>,
    ready_has_dnf: Cell<bool>,
    ready_ostree_only: Cell<bool>,
    ignore_select_all: Cell<bool>,
    source_filter: Cell<sidebar::SourceFilter>,
    #[cfg_attr(not(test), allow(dead_code))] // Verified by headless widget E2E tests.
    ready_toolbar: ToolbarView,
    #[cfg_attr(not(test), allow(dead_code))] // Verified by headless widget E2E tests.
    done_toolbar: ToolbarView,
    window_title: WindowTitle,
    /// Un-narrowed subtitle. Header paint reads [`Widgets::narrow`] so a later render keeps it hidden.
    header_subtitle: RefCell<String>,
    compact: Cell<bool>,
    narrow: Cell<bool>,
    sidebar_open: Cell<bool>,
    ignore_sidebar_toggle: Cell<bool>,
    sidebar_toggle: ToggleButton,
    sidebar_close_btn: Button,
    sidebar: sidebar::Sidebar,
    idle_cleanup_slot: gtk::Box,
    done_cleanup_slot: gtk::Box,
    idle_cleanup: CleanupCard,
    done_cleanup: CleanupCard,
    cleanup_plan: RefCell<Option<CleanupPlan>>,
    cleanup_running: Cell<bool>,
    cleanup_cancel: RefCell<Option<WorkCancel>>,
    idle_upgrade_slot: gtk::Box,
    ready_upgrade_slot: gtk::Box,
    done_upgrade_slot: gtk::Box,
    idle_upgrade: sidebar::UpgradeCard,
    ready_upgrade: sidebar::UpgradeCard,
    done_upgrade: sidebar::UpgradeCard,
    release_upgrade_version: Cell<Option<u32>>,
    release_upgrade_days: Cell<Option<u32>>,
    sidebar_upgrade_allowed: Cell<bool>,
    inline_upgrade_slot: Cell<sidebar::InlineUpgradeSlot>,
    persist_prefs: Cell<bool>,
    prefs: RefCell<prefs::UiPrefs>,
    prefs_save_source: RefCell<Option<glib::SourceId>>,
    source_availability: RefCell<BTreeMap<String, SourceAvailability>>,
    header_refresh: Button,
    stack: Stack,
    toast: ToastOverlay,
    idle_page: StatusPage,
    idle_btn: Button,
    idle_log: Button,
    /// True only on the first-run "Check for Updates" page, so Enter starts a check.
    focus_idle_check: Cell<bool>,
    auth_page: StatusPage,
    auth_cancel: Button,
    check_progress: ProgressBar,
    check_progress_meta: Label,
    check_progress_pct: Label,
    check_list_header_clamp: libadwaita::Clamp,
    check_list_scroll: gtk::ScrolledWindow,
    check_queue: queue_list::QueueList,
    ready_banner: Banner,
    ready_filter_clamp: libadwaita::Clamp,
    ready_selection_bar: libadwaita::Clamp,
    ready_select_all: gtk::CheckButton,
    ready_selection_summary: Label,
    ready_search: gtk::SearchEntry,
    ready_filter_status: Label,
    ready_clear_filter: Button,
    ready_empty_clear_btn: Button,
    ready_list_stack: Stack,
    ready_queue: queue_list::QueueList,
    ready_update: Button,
    ready_split_update: libadwaita::SplitButton,
    run_stop: Button,
    stage_download: Label,
    stage_prepare: Label,
    stage_install: Label,
    stage_verify: Label,
    run_stall: Banner,
    run_progress: ProgressBar,
    run_progress_meta: Label,
    run_progress_pct: Label,
    progress_ring: charts::ProgressRing,
    now_playing_badge: Label,
    now_playing_title: Label,
    now_playing_subtitle: Label,
    now_playing_size: Label,
    now_playing_status_stack: Stack,
    now_playing_status_icon: gtk::Image,
    run_list_scroll: gtk::ScrolledWindow,
    run_list_slot: gtk::Box,
    run_queue: queue_list::QueueList,
    run_completed_group: PreferencesGroup,
    run_completed: ExpanderRow,
    run_completed_rows: RefCell<Vec<gtk::Widget>>,
    run_completed_keys: RefCell<Vec<String>>,
    run_completed_user_open: Cell<bool>,
    ignore_expand: Cell<bool>,
    console_sheet: BottomSheet,
    console_toggle: Button,
    console_chevron: gtk::Image,
    console_line: Label,
    console_full: TextView,
    console_copy_btn: Button,
    console_close_btn: Button,
    done_btn: Button,
    done_retry_btn: Button,
    done_summary_clamp: libadwaita::Clamp,
    done_summary_detail: Label,
    done_reboot_clamp: libadwaita::Clamp,
    done_reboot_card: gtk::Box,
    done_reboot_leading_stack: Stack,
    done_reboot_icon: gtk::Image,
    done_reboot_title: Label,
    done_reboot_detail: Label,
    done_reboot_cancel_btn: Button,
    done_reboot_btn: Button,
    done_problem_banner: Banner,
    done_installed_header_clamp: libadwaita::Clamp,
    done_installed_heading: Label,
    done_installed_scroll: gtk::ScrolledWindow,
    done_queue: queue_list::QueueList,
    fail_page: StatusPage,
    fail_retry: Button,
    /// Last byte from the backend, including a carriage-return redraw.
    /// `None` until this run paints the Running page, so auth time is not quiet time.
    last_output: Cell<Option<Instant>>,
    cache_cursor: RefCell<Option<(PathBuf, u64)>>,
    notification_sent: Cell<bool>,
    last_notification_title: RefCell<Option<String>>,
    reboot_monitor: RefCell<RebootMonitorState>,
    reboot_watcher: RefCell<Option<RebootWatcherHandle>>,
    reboot_watcher_gen: Cell<u64>,
}

fn set_accessible_label(widget: &impl IsA<gtk::Accessible>, label: &str) {
    widget.update_property(&[gtk::accessible::Property::Label(label)]);
}

fn widgets_from_builder(builder: &Builder, window: ApplicationWindow) -> Rc<Widgets> {
    let sidebar_host: gtk::Box = obj(builder, "sidebar_host");
    let sidebar = sidebar::Sidebar::new();
    sidebar_host.append(sidebar.root());

    let inspector_host: gtk::Box = obj(builder, "inspector_host");
    let inspector = inspector::PackageInspector::new();
    inspector_host.append(inspector.root());

    let activity_log_host: gtk::Box = obj(builder, "activity_log_host");
    let activity_log = activity_log::ActivityLogView::new();
    activity_log_host.append(activity_log.root());

    let history_host: gtk::Box = obj(builder, "history_host");
    let history_view = history::HistoryView::new();
    history_host.append(history_view.root());

    let check_queue = queue_list::QueueList::new(queue_list::QueueRowMode::Review);
    let check_list_clamp: libadwaita::ClampScrollable = obj(builder, "check_list_clamp");
    check_list_clamp.set_child(Some(check_queue.list_view()));

    let ready_queue = queue_list::QueueList::new(queue_list::QueueRowMode::Review);
    let ready_list_clamp: libadwaita::ClampScrollable = obj(builder, "ready_list_clamp");
    ready_list_clamp.set_child(Some(ready_queue.list_view()));

    let run_queue = queue_list::QueueList::new(queue_list::QueueRowMode::Running);
    run_queue.list_view().add_css_class("inline");
    let run_list_slot: gtk::Box = obj(builder, "run_list_slot");
    run_list_slot.append(run_queue.list_view());

    let done_queue = queue_list::QueueList::new(queue_list::QueueRowMode::Finished);
    let done_list_clamp: libadwaita::ClampScrollable = obj(builder, "done_list_clamp");
    done_list_clamp.set_child(Some(done_queue.list_view()));

    let idle_cleanup_slot: gtk::Box = obj(builder, "idle_cleanup_slot");
    let idle_cleanup = CleanupCard::new_inline();
    idle_cleanup_slot.append(idle_cleanup.root());

    let done_cleanup_slot: gtk::Box = obj(builder, "done_cleanup_slot");
    let done_cleanup = CleanupCard::new_inline();
    done_cleanup_slot.append(done_cleanup.root());

    let idle_upgrade_slot: gtk::Box = obj(builder, "idle_upgrade_slot");
    let idle_upgrade = sidebar::UpgradeCard::new_inline();
    idle_upgrade_slot.append(idle_upgrade.root());

    let ready_upgrade_slot: gtk::Box = obj(builder, "ready_upgrade_slot");
    let ready_upgrade = sidebar::UpgradeCard::new_inline();
    ready_upgrade_slot.append(ready_upgrade.root());

    let done_upgrade_slot: gtk::Box = obj(builder, "done_upgrade_slot");
    let done_upgrade = sidebar::UpgradeCard::new_inline();
    done_upgrade_slot.append(done_upgrade.root());

    let now_playing_ring_slot: gtk::Box = obj(builder, "now_playing_ring_slot");
    let progress_ring = charts::ProgressRing::new();
    now_playing_ring_slot.append(progress_ring.widget());

    let sidebar_toggle: ToggleButton = obj(builder, "sidebar_toggle");
    let sidebar_close_btn: Button = obj(builder, "sidebar_close_btn");
    let back_to_updates_btn: Button = obj(builder, "back_to_updates_btn");
    let header_refresh: Button = obj(builder, "header_refresh");
    let header_menu: gtk::MenuButton = obj(builder, "header_menu");
    let console_toggle: Button = obj(builder, "console_toggle");
    let console_close_btn: Button = obj(builder, "console_close_btn");
    set_accessible_label(&sidebar_toggle, "Toggle Sidebar");
    set_accessible_label(&sidebar_close_btn, "Return to Updates");
    set_accessible_label(&back_to_updates_btn, "Back to Updates");
    set_accessible_label(&header_refresh, "Refresh");
    set_accessible_label(&header_menu, "Main Menu");
    set_accessible_label(&console_toggle, "Toggle Live Console");
    set_accessible_label(&console_close_btn, "Close Live Console");

    bind_style_manager(&window);

    Rc::new(Widgets {
        window,
        split_view: obj(builder, "split_view"),
        detail_toolbar: obj(builder, "detail_toolbar"),
        detail_view: Cell::new(DetailView::Updates),
        detail_view_stack: obj(builder, "detail_view_stack"),
        back_to_updates_btn,
        inspector_split: obj(builder, "inspector_split"),
        inspector,
        inspected_id: RefCell::new(None),
        activity_log,
        history_view,
        history_loaded: Cell::new(false),
        ostree_booted: Cell::new(false),
        native_dnf_available: Cell::new(false),
        native_fwupd_available: Cell::new(false),
        apply_mode: Cell::new(ApplyMode::Live),
        apply_menu_kind: Cell::new(ApplyMenuKind::Standard),
        ready_has_ostree: Cell::new(false),
        ready_has_dnf: Cell::new(false),
        ready_ostree_only: Cell::new(false),
        ignore_select_all: Cell::new(false),
        source_filter: Cell::new(sidebar::SourceFilter::All),
        ready_toolbar: obj(builder, "ready_toolbar"),
        done_toolbar: obj(builder, "done_toolbar"),
        window_title: obj(builder, "window_title"),
        header_subtitle: RefCell::new(String::new()),
        compact: Cell::new(false),
        narrow: Cell::new(false),
        sidebar_open: Cell::new(true),
        ignore_sidebar_toggle: Cell::new(false),
        sidebar_toggle,
        sidebar_close_btn,
        sidebar,
        idle_cleanup_slot,
        done_cleanup_slot,
        idle_cleanup,
        done_cleanup,
        cleanup_plan: RefCell::new(None),
        cleanup_running: Cell::new(false),
        cleanup_cancel: RefCell::new(None),
        idle_upgrade_slot,
        ready_upgrade_slot,
        done_upgrade_slot,
        idle_upgrade,
        ready_upgrade,
        done_upgrade,
        release_upgrade_version: Cell::new(None),
        release_upgrade_days: Cell::new(None),
        sidebar_upgrade_allowed: Cell::new(true),
        inline_upgrade_slot: Cell::new(sidebar::InlineUpgradeSlot::Idle),
        persist_prefs: Cell::new(false),
        prefs: RefCell::new(prefs::UiPrefs::default()),
        prefs_save_source: RefCell::new(None),
        source_availability: RefCell::new(default_source_availability()),
        header_refresh,
        stack: obj(builder, "stack"),
        toast: obj(builder, "toast"),
        idle_page: obj(builder, "idle_page"),
        idle_btn: obj(builder, "idle_btn"),
        idle_log: obj(builder, "idle_log"),
        focus_idle_check: Cell::new(false),
        auth_page: obj(builder, "auth_page"),
        auth_cancel: obj(builder, "auth_cancel"),
        check_progress: obj(builder, "check_progress"),
        check_progress_meta: obj(builder, "check_progress_meta"),
        check_progress_pct: obj(builder, "check_progress_pct"),
        check_list_header_clamp: obj(builder, "check_list_header_clamp"),
        check_list_scroll: obj(builder, "check_list_scroll"),
        check_queue,
        ready_banner: obj(builder, "ready_banner"),
        ready_filter_clamp: obj(builder, "ready_filter_clamp"),
        ready_selection_bar: obj(builder, "ready_selection_bar"),
        ready_select_all: obj(builder, "ready_select_all"),
        ready_selection_summary: obj(builder, "ready_selection_summary"),
        ready_search: obj(builder, "ready_search"),
        ready_filter_status: obj(builder, "ready_filter_status"),
        ready_clear_filter: obj(builder, "ready_clear_filter"),
        ready_empty_clear_btn: obj(builder, "ready_empty_clear_btn"),
        ready_list_stack: obj(builder, "ready_list_stack"),
        ready_queue,
        ready_update: obj(builder, "ready_update"),
        ready_split_update: obj(builder, "ready_split_update"),
        run_stop: obj(builder, "run_stop"),
        stage_download: obj(builder, "stage_download"),
        stage_prepare: obj(builder, "stage_prepare"),
        stage_install: obj(builder, "stage_install"),
        stage_verify: obj(builder, "stage_verify"),
        run_stall: obj(builder, "run_stall"),
        run_progress: obj(builder, "run_progress"),
        run_progress_meta: obj(builder, "run_progress_meta"),
        run_progress_pct: obj(builder, "run_progress_pct"),
        progress_ring,
        now_playing_badge: obj(builder, "now_playing_badge"),
        now_playing_title: obj(builder, "now_playing_title"),
        now_playing_subtitle: obj(builder, "now_playing_subtitle"),
        now_playing_size: obj(builder, "now_playing_size"),
        now_playing_status_stack: obj(builder, "now_playing_status_stack"),
        now_playing_status_icon: obj(builder, "now_playing_status_icon"),
        run_list_scroll: obj(builder, "run_list_scroll"),
        run_list_slot,
        run_queue,
        run_completed_group: obj(builder, "run_completed_group"),
        run_completed: obj(builder, "run_completed"),
        run_completed_rows: RefCell::new(Vec::new()),
        run_completed_keys: RefCell::new(Vec::new()),
        run_completed_user_open: Cell::new(false),
        ignore_expand: Cell::new(false),
        console_sheet: obj(builder, "console_sheet"),
        console_toggle,
        console_chevron: obj(builder, "console_chevron"),
        console_line: obj(builder, "console_line"),
        console_full: obj(builder, "console_full"),
        console_copy_btn: obj(builder, "console_copy_btn"),
        console_close_btn,
        done_btn: obj(builder, "done_btn"),
        done_retry_btn: obj(builder, "done_retry_btn"),
        done_summary_clamp: obj(builder, "done_summary_clamp"),
        done_summary_detail: obj(builder, "done_summary_detail"),
        done_reboot_clamp: obj(builder, "done_reboot_clamp"),
        done_reboot_card: obj(builder, "done_reboot_card"),
        done_reboot_leading_stack: obj(builder, "done_reboot_leading_stack"),
        done_reboot_icon: obj(builder, "done_reboot_icon"),
        done_reboot_title: obj(builder, "done_reboot_title"),
        done_reboot_detail: obj(builder, "done_reboot_detail"),
        done_reboot_cancel_btn: obj(builder, "done_reboot_cancel_btn"),
        done_reboot_btn: obj(builder, "done_reboot_btn"),
        done_problem_banner: obj(builder, "done_problem_banner"),
        done_installed_header_clamp: obj(builder, "done_installed_header_clamp"),
        done_installed_heading: obj(builder, "done_installed_heading"),
        done_installed_scroll: obj(builder, "done_installed_scroll"),
        done_queue,
        fail_page: obj(builder, "fail_page"),
        fail_retry: obj(builder, "fail_retry"),
        last_output: Cell::new(None),
        cache_cursor: RefCell::new(None),
        notification_sent: Cell::new(false),
        last_notification_title: RefCell::new(None),
        reboot_monitor: RefCell::new(RebootMonitorState::default()),
        reboot_watcher: RefCell::new(None),
        reboot_watcher_gen: Cell::new(0),
    })
}

fn sync_dark_class(style_mgr: &StyleManager, window: &ApplicationWindow) {
    if style_mgr.is_dark() {
        window.add_css_class("is-dark");
    } else {
        window.remove_css_class("is-dark");
    }
}

fn bind_style_manager(window: &ApplicationWindow) {
    let style_mgr = StyleManager::default();
    sync_dark_class(&style_mgr, window);
    let win_weak = window.downgrade();
    let handler_id = style_mgr.connect_dark_notify(move |mgr| {
        if let Some(win) = win_weak.upgrade() {
            sync_dark_class(mgr, &win);
        }
    });
    let mgr_for_destroy = style_mgr.clone();
    let handler_cell = Cell::new(Some(handler_id));
    window.connect_destroy(move |_| {
        if let Some(id) = handler_cell.take() {
            mgr_for_destroy.disconnect(id);
        }
    });
}

fn is_compact_viewport(w: &Widgets) -> bool {
    w.compact.get() || w.narrow.get()
}

fn effective_sidebar_collapsed(w: &Widgets) -> bool {
    is_compact_viewport(w) || !w.sidebar_open.get()
}

fn sync_shell_layout(w: &Widgets) {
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

fn can_selective_apply(packages: &[Package], native_dnf: bool, native_fwupd: bool) -> bool {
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

fn sync_sidebar_categories(w: &Widgets, state: &AppState) {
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

fn apply_source_preference_change(
    w: &Rc<Widgets>,
    state: &Rc<RefCell<AppState>>,
    pref_key: &str,
    enabled: bool,
) {
    w.prefs
        .borrow_mut()
        .set_source_enabled(pref_key, enabled);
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

fn apply_run_log_preference_change(
    w: &Rc<Widgets>,
    update: preferences::RunLogPrefsUpdate,
) {
    {
        let mut prefs = w.prefs.borrow_mut();
        prefs.run_log_enabled = update.enabled;
        prefs.log_retention_days = fedora_updater::run_log::normalize_retention_days(update.retention_days);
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

#[cfg(test)]
impl Widgets {
    fn for_test() -> Rc<Self> {
        let builder = Builder::from_string(WINDOW_UI);
        let window: ApplicationWindow = obj(&builder, "window");
        widgets_from_builder(&builder, window)
    }
}

fn apply_preview_config(cfg: &preview::PreviewConfig, w: &Widgets) {
    w.ostree_booted.set(cfg.ostree_booted);
    *w.source_availability.borrow_mut() =
        default_source_availability_for_host(cfg.ostree_booted);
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
    provider.load_from_string(include_str!("../style.css"));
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
        widgets.done_problem_banner.connect_button_clicked(move |_| {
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

fn close_inspector(w: &Widgets) {
    *w.inspected_id.borrow_mut() = None;
    if w.inspector_split.shows_sidebar() {
        w.inspector_split.set_show_sidebar(false);
    }
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.clear_selection();
    }
}

fn open_or_toggle_inspector(w: &Widgets, pkg: Package) {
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

fn sync_inspector_from_packages(w: &Widgets, packages: &[Package], active_queue: &queue_list::QueueList) {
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

fn apply_source_filter(w: &Widgets, filter: sidebar::SourceFilter, package_count: usize) {
    w.source_filter.set(filter);
    w.sidebar.select_source(filter);
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.set_source_filter(filter);
    }
    update_ready_filter_chrome(w, package_count);
}

fn reset_filters(w: &Widgets, package_count: usize) {
    if !w.ready_search.text().is_empty() {
        w.ready_search.set_text("");
    }
    for queue in [&w.check_queue, &w.ready_queue, &w.run_queue, &w.done_queue] {
        queue.set_query("");
    }
    apply_source_filter(w, sidebar::SourceFilter::All, package_count);
}

fn update_ready_filter_chrome(w: &Widgets, total_packages: usize) {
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

    w.ready_list_stack.set_visible_child_name(if matched > 0 {
        "list"
    } else {
        "empty-filter"
    });
}

fn sync_apply_mode_action_state(w: &Widgets, mode: ApplyMode, canonical: &str) {
    w.apply_mode.set(mode);
    if let Some(action) = w
        .window
        .lookup_action("apply-mode")
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_state(&canonical.to_variant());
    }
}

fn update_ready_selection_chrome(w: &Widgets) {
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

fn paint_activity_log_chrome(w: &Widgets, matched: usize, total: usize) {
    let sub = activity_log_subtitle(matched, total);
    w.detail_toolbar.set_top_bar_style(ToolbarStyle::Raised);
    w.detail_toolbar.set_bottom_bar_style(ToolbarStyle::Flat);
    w.back_to_updates_btn.set_visible(true);
    w.header_refresh.set_visible(false);
    w.run_stop.set_visible(false);
    sync_console_drawer(w, false);
    paint_header(w, HeaderView::ActivityLog { subtitle: &sub });
}

fn paint_history_chrome(w: &Widgets, matched: usize, total: usize) {
    let sub = history_subtitle(matched, total);
    w.detail_toolbar.set_top_bar_style(ToolbarStyle::Raised);
    w.detail_toolbar.set_bottom_bar_style(ToolbarStyle::Flat);
    w.back_to_updates_btn.set_visible(true);
    w.header_refresh.set_visible(false);
    w.run_stop.set_visible(false);
    sync_console_drawer(w, false);
    paint_header(w, HeaderView::History { subtitle: &sub });
}

fn spawn_history_load(widgets: &Rc<Widgets>) {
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

fn spawn_native_capability_probe(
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

fn switch_detail_view(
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

fn build_live_issue_diagnostics(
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
        widgets.activity_log.wire(console.clone(), move |matched, total| {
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

fn prepare_for_operation(
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Widgets,
) {
    cancel_cleanup_work(widgets);
    stop_reboot_monitor(widgets);
    close_inspector(widgets);
    reset_filters(widgets, 0);
    widgets.detail_view.set(DetailView::Updates);
    widgets.sidebar.select_view(DetailView::Updates);
    widgets.detail_view_stack.set_visible_child_name("updates");
    clear_console(console, widgets);
}

fn start_check(
    state: &Rc<RefCell<AppState>>,
    console: &Rc<RefCell<ConsoleBuffer>>,
    widgets: &Rc<Widgets>,
    tx: async_channel::Sender<WorkerMsg>,
    then_apply: bool,
) {
    if !state.borrow().can_start_check() {
        let _ = dispatch(state, console, widgets, Event::StartCheck { then_apply }, true);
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
    if dispatch(state, console, widgets, Event::StartCheck { then_apply }, true).is_err() {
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

fn trigger_apply_from_ready(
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
    let (packages, partial_sources) = {
        let st = state.borrow();
        (st.packages().to_vec(), st.partial_apply_sources.clone())
    };
    if apply_skips_helper_auth_ui_with_partial(
        &packages,
        mode,
        widgets.native_dnf_available.get(),
        widgets.native_fwupd_available.get(),
        &partial_sources,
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
    let config = widgets.prefs.borrow().source_config();
    run_apply_all_with_options(tx, packages, mode, config, partial_sources);
}

fn begin_apply(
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
    run_apply_transition(state, console, widgets, tx, Event::StartApply, ApplyMode::Live);
}

fn begin_apply_selected(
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

fn dispatch(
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
fn commit_session_started(state: &Rc<RefCell<AppState>>) -> Result<bool, state::TransitionError> {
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

fn maybe_send_completion_notification(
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

fn withdraw_completion_notification(w: &Widgets) {
    if let Some(app) = w.window.application() {
        app.withdraw_notification(COMPLETION_NOTIFICATION_ID);
    }
    *w.last_notification_title.borrow_mut() = None;
    w.notification_sent.set(false);
}

fn stop_reboot_monitor(w: &Widgets) {
    w.reboot_watcher_gen
        .set(w.reboot_watcher_gen.get().wrapping_add(1));
    if let Some(handle) = w.reboot_watcher.borrow_mut().take() {
        handle.stop();
    }
    *w.reboot_monitor.borrow_mut() = RebootMonitorState::default();
}

fn cancel_pending_auto_reboot(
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

fn apply_reboot_probe(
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

fn start_reboot_monitor(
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

fn handle_worker(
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
fn handle_worker_with(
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
fn handle_worker_with_reboot(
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
    let apply_finished =
        matches!(ev, Event::ApplyComplete { .. }) || (was_running && matches!(ev, Event::Fail { .. }));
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

fn clear_console(console: &Rc<RefCell<ConsoleBuffer>>, widgets: &Widgets) {
    console.borrow_mut().clear();
    widgets.console_full.buffer().set_text("");
    widgets.console_line.set_text("Starting…");
    widgets.activity_log.clear();
    if widgets.detail_view.get() == DetailView::ActivityLog {
        paint_activity_log_chrome(widgets, 0, 0);
    }
}

fn sync_console_drawer(w: &Widgets, show: bool) {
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

fn record_console_output(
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
        .bind_property("bottom-bar-height", &widgets.detail_view_stack, "margin-bottom")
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

fn paint_header(w: &Widgets, view: HeaderView<'_>) {
    let full = window_header(view, false);
    *w.header_subtitle.borrow_mut() = full.subtitle;
    w.window_title.set_title(&full.title);
    apply_header_subtitle(w);
}

fn apply_header_subtitle(w: &Widgets) {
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

fn paint_quiet_chrome_with(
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

fn refresh_quiet_chrome(state: &Rc<RefCell<AppState>>, w: &Rc<Widgets>) {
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

fn stop_apply(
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
    w.run_queue.sync(&remaining, active_id, running.work_progress);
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

fn sync_release_upgrade_cards(w: &Widgets) {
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

fn paint_release_upgrade(w: &Widgets, version: Option<u32>, days: Option<u32>) {
    w.release_upgrade_version.set(version);
    w.release_upgrade_days.set(days);
    sync_release_upgrade_cards(w);
}

fn sync_cleanup_cards(w: &Widgets, state: &AppState) {
    let plan = w.cleanup_plan.borrow();
    let running = w.cleanup_running.get();
    let on_idle_current = matches!(state.phase, Phase::Idle(IdleScreen::Current { .. }));
    let on_done = matches!(state.phase, Phase::Done { .. });

    w.idle_cleanup.paint(plan.as_ref(), running, on_idle_current);
    w.idle_cleanup_slot
        .set_visible(w.idle_cleanup.root().get_visible());

    w.done_cleanup.paint(plan.as_ref(), running, on_done);
    w.done_cleanup_slot
        .set_visible(w.done_cleanup.root().get_visible());
}

fn cancel_cleanup_work(w: &Widgets) {
    if let Some(token) = w.cleanup_cancel.borrow_mut().take() {
        token.cancel();
    }
}

fn spawn_cleanup_discovery(state: &Rc<RefCell<AppState>>, widgets: &Rc<Widgets>) {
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

fn spawn_cleanup_run(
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

fn toolbar_styles_for_phase(phase: &Phase) -> (ToolbarStyle, ToolbarStyle) {
    match phase {
        Phase::Idle(_) | Phase::Authenticating { .. } | Phase::Failed { .. } => {
            (ToolbarStyle::Flat, ToolbarStyle::Flat)
        }
        Phase::Checking { .. }
        | Phase::Ready { .. }
        | Phase::Running(_)
        | Phase::Done { .. } => (ToolbarStyle::Raised, ToolbarStyle::Raised),
    }
}

fn spawn_release_lookup(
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

fn render(state: &AppState, console: &ConsoleBuffer, w: &Widgets) {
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
                .set_text(&done_clean_summary_for_packages(upgraded, packages, duration));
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
            w.done_reboot_leading_stack.set_visible_child_name(
                if reboot_chrome.show_spinner {
                    "spinner"
                } else {
                    "icon"
                },
            );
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

#[cfg(test)]
mod tests {
    fn object_block<'a>(xml: &'a str, id: &str) -> &'a str {
        let needle = format!("id=\"{id}\"");
        let id_pos = xml
            .find(&needle)
            .unwrap_or_else(|| panic!("window.ui missing id={id}"));
        let start = xml[..id_pos]
            .rfind("<object")
            .unwrap_or_else(|| panic!("missing <object> opening tag before id={id}"));
        let mut depth = 0usize;
        let mut i = start;
        while let Some(rel) = xml[i..].find('<') {
            let tag_start = i + rel;
            let rest = &xml[tag_start..];
            if rest.starts_with("</object>") {
                depth -= 1;
                let tag_end = tag_start + "</object>".len();
                if depth == 0 {
                    return &xml[start..tag_end];
                }
                i = tag_end;
            } else if rest.starts_with("<object")
                && rest.as_bytes().get("<object".len()).is_some_and(|b| {
                    matches!(b, b' ' | b'\n' | b'\r' | b'\t' | b'>' | b'/')
                })
            {
                let close_rel = rest.find('>').expect("unclosed <object tag");
                let tag_end = tag_start + close_rel + 1;
                if !xml[tag_start..tag_end].ends_with("/>") {
                    depth += 1;
                }
                i = tag_end;
            } else {
                i = tag_start + 1;
            }
        }
        panic!("unclosed <object> block for id={id}");
    }

    #[test]
    fn window_template_has_adwaita_pages() {
        let xml = super::WINDOW_UI;
        let ids = super::super::builder_ids_in_source(include_str!("window.rs"));
        assert!(!ids.is_empty());
        for id in ids {
            assert!(
                xml.contains(&format!("id=\"{id}\"")),
                "window.ui missing id={id}"
            );
        }

        let compact_at = xml
            .find("id=\"compact_breakpoint\"")
            .expect("compact_breakpoint");
        let narrow_at = xml
            .find("id=\"narrow_breakpoint\"")
            .expect("narrow_breakpoint");
        assert!(
            compact_at < narrow_at,
            "widest breakpoint (720px) must precede narrower breakpoint (500px)"
        );
        assert!(object_block(xml, "compact_breakpoint").contains("max-width: 720px"));
        assert!(object_block(xml, "narrow_breakpoint").contains("max-width: 500px"));

        let split_block = object_block(xml, "split_view");
        assert!(split_block.contains("AdwNavigationSplitView"));
        assert!(split_block.contains("min-sidebar-width"));
        assert!(split_block.contains("max-sidebar-width"));
        assert!(split_block.contains("sidebar-width-fraction"));

        assert!(object_block(xml, "sidebar_toggle").contains("sidebar-show-symbolic"));
        assert!(
            !xml.contains("id=\"upgrade_notice\""),
            "persistent top toolbar upgrade_notice must be removed in Observatory"
        );
        assert!(
            object_block(xml, "ready_toolbar")
                .contains("<property name=\"bottom-bar-style\">1</property>")
        );
        assert!(
            object_block(xml, "done_toolbar")
                .contains("<property name=\"bottom-bar-style\">1</property>")
        );

        assert!(
            object_block(xml, "stack").contains("vhomogeneous"),
            "stack must size every page to the window so Done/Idle fill after apply"
        );
        assert!(
            object_block(xml, "idle_page").contains("vexpand"),
            "idle status page must expand to fill the stack"
        );

        let header_at = xml.find("id=\"header_menu\"").expect("header_menu");
        // AdwHeaderBar.pack_end prepends. The first end child is the trailing
        // app button, so the menu is emitted before Stop.
        let stop_at = xml.find("id=\"run_stop\"").expect("run_stop");
        assert!(
            header_at < stop_at,
            "pack_end prepends: list the menu before Stop so Stop is the start-side button"
        );
        assert!(xml.contains("win.preferences"));
        assert!(xml.contains("win.report-issue"));
        assert!(xml.contains("win.about"));

        let installed_at = xml
            .find("id=\"done_installed_heading\"")
            .expect("done_installed_heading");
        let done_btn_at = xml.find("id=\"done_btn\"").expect("done_btn");
        assert!(
            installed_at < done_btn_at,
            "installed list sits above the summary actions"
        );

        let stall_at = xml.find("id=\"run_stall\"").expect("run_stall");
        let card_at = xml.find("id=\"current_package\"").expect("current_package");
        let scroll_at = xml.find("id=\"run_list_scroll\"").expect("run_list_scroll");
        let list_at = xml.find("id=\"run_list_slot\"").expect("run_list_slot");
        let completed_at = xml.find("id=\"run_completed\"").expect("run_completed");
        assert!(
            stall_at < card_at
                && card_at < scroll_at
                && scroll_at < list_at
                && list_at < completed_at,
            "running page layout order: run_stall < current_package < run_list_scroll < run_list_slot < run_completed"
        );

        let scroll_block = object_block(xml, "run_list_scroll");
        assert!(
            scroll_block.contains("propagate-natural-height"),
            "run_list_scroll must not propagate the package list height to the window"
        );
        assert!(scroll_block.contains("id=\"run_list_slot\""));
        assert!(
            scroll_block.contains("id=\"run_completed\""),
            "completed expander must live inside run_list_scroll alongside remaining work"
        );

        // Observatory 1.2, 1.3 & 2.3 additions: BottomSheet console, status stack, stage breadcrumbs, Done closure, History & selective UI.
        assert!(object_block(xml, "detail_view_stack").contains("activity-log"));
        assert!(object_block(xml, "detail_view_stack").contains("history"));
        assert!(xml.contains("id=\"ready_selection_bar\""));
        assert!(object_block(xml, "ready_select_all").contains("GtkCheckButton"));
        let sheet_block = object_block(xml, "console_sheet");
        assert!(sheet_block.contains("AdwBottomSheet"));
        assert!(sheet_block.contains("id=\"console_toggle\""));
        assert!(sheet_block.contains("id=\"console_full\""));
        assert!(!xml.contains("id=\"console_drawer\""));
        assert!(!xml.contains("id=\"reboot_banner\""));

        let status_stack = object_block(xml, "now_playing_status_stack");
        assert!(status_stack.contains("AdwSpinner"));
        assert!(status_stack.contains("id=\"now_playing_status_icon\""));
        assert!(status_stack.contains("<property name=\"transition-type\">1</property>"));
        assert!(status_stack.contains("<property name=\"transition-duration\">150</property>"));
        assert!(status_stack.contains("<property name=\"width-request\">22</property>"));
        assert!(status_stack.contains("<property name=\"height-request\">22</property>"));
        for stage_id in [
            "stage_download",
            "stage_prepare",
            "stage_install",
            "stage_verify",
        ] {
            assert!(xml.contains(&format!("id=\"{stage_id}\"")));
        }
        assert!(xml.contains("id=\"done_summary_clamp\""));
        assert!(xml.contains("id=\"done_reboot_clamp\""));

        let insp_block = object_block(xml, "inspector_split");
        assert!(insp_block.contains("AdwOverlaySplitView"));
        assert!(insp_block.contains("max-sidebar-width"));
        for clamp_id in [
            "check_list_clamp",
            "ready_list_clamp",
            "done_list_clamp",
        ] {
            assert!(object_block(xml, clamp_id).contains("AdwClampScrollable"));
        }
        assert!(object_block(xml, "ready_search").contains("GtkSearchEntry"));
        assert!(object_block(xml, "ready_split_update").contains("AdwSplitButton"));
    }

    #[test]
    fn session_started_commit_leaves_auth_and_panics_if_a_borrow_is_held() {
        use fedora_updater::model::AuthPurpose;
        use fedora_updater::state::Phase;
        use std::cell::RefCell;
        use std::panic::{catch_unwind, AssertUnwindSafe};
        use std::rc::Rc;

        let authenticating = || {
            Rc::new(RefCell::new(fedora_updater::state::AppState {
                phase: Phase::Authenticating {
                    purpose: AuthPurpose::Check,
                    packages: vec![],
                    last_checked: None,
                },
                ..Default::default()
            }))
        };

        let state = authenticating();
        assert!(super::commit_session_started(&state).expect("SessionReady"));
        assert!(
            matches!(state.borrow().phase, Phase::Checking { .. }),
            "a finished polkit session must leave Authenticating"
        );

        let state = authenticating();
        let held = state.borrow();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = super::commit_session_started(&state);
        }));
        std::panic::set_hook(prev_hook);
        assert!(
            panicked.is_err(),
            "a held Ref must panic on the session write, not skip it"
        );
        drop(held);
        assert!(
            matches!(
                state.borrow().phase,
                Phase::Authenticating {
                    purpose: AuthPurpose::Check,
                    ..
                }
            ),
            "the panicked write must leave the phase on Authenticating"
        );
    }

    fn collect_descendants<T: gtk::glib::object::IsA<gtk::Widget>>(
        root: &impl gtk::glib::object::IsA<gtk::Widget>,
        out: &mut Vec<T>,
    ) {
        use gtk::prelude::*;

        let mut child = root.as_ref().first_child();
        while let Some(widget) = child {
            let next = widget.next_sibling();
            if let Ok(typed) = widget.clone().downcast::<T>() {
                out.push(typed);
            }
            collect_descendants(&widget, out);
            child = next;
        }
    }

    fn verify_rows_widgets() {
        use super::super::rows;
        use fedora_updater::model::{Package, PackageStatus, UpdateSource};
        use gtk::prelude::*;
        use libadwaita::prelude::*;

        for (source, badge, cls) in [
            (UpdateSource::Dnf, "DNF", "src-dnf"),
            (UpdateSource::RpmOstree, "OSTREE", "src-ostree"),
            (UpdateSource::FlatpakUser, "FP", "src-flatpak"),
            (UpdateSource::FlatpakSystem, "FP", "src-flatpak"),
            (UpdateSource::GnomeExtensions, "EXT", "src-ext"),
            (UpdateSource::Homebrew, "BREW", "src-brew"),
            (UpdateSource::Rustup, "RUST", "src-toolchain"),
            (UpdateSource::Mise, "MISE", "src-toolchain"),
            (UpdateSource::Distrobox, "DBOX", "src-container"),
            (UpdateSource::Toolbx, "TBX", "src-container"),
            (UpdateSource::CustomHook, "HOOK", "src-hook"),
            (UpdateSource::Firmware, "FW", "src-firmware"),
        ] {
            let lbl = rows::source_badge(source);
            assert_eq!(lbl.label().as_str(), badge);
            assert_eq!(lbl.width_chars(), 3);
            assert!(lbl.has_css_class("package-badge"));
            assert!(lbl.has_css_class(cls));
        }

        // finished_row: omits redundant `· System` / `· Apps`, marks completed when requested, keeps Failed & size.
        let mut done_pkg = Package::new_dnf("openssl", "x86_64", "3.2.2", "updates");
        done_pkg.size_bytes = Some(2 * 1024 * 1024);
        done_pkg.status = PackageStatus::Completed;
        let done_unmarked = rows::finished_row(&done_pkg, false);
        assert!(!done_unmarked.subtitle().unwrap_or_default().contains("· System"));
        let mut done_labels = Vec::new();
        collect_descendants::<gtk::Label>(&done_unmarked, &mut done_labels);
        assert!(!done_labels.iter().any(|l| l.label().as_str() == "done"));
        assert!(done_labels.iter().any(|l| l.label().as_str() == "2.0 MB"));

        let done_marked = rows::finished_row(&done_pkg, true);
        let mut marked_labels = Vec::new();
        collect_descendants::<gtk::Label>(&done_marked, &mut marked_labels);
        assert!(marked_labels.iter().any(|l| l.label().as_str() == "done"));
        assert!(marked_labels.iter().any(|l| l.label().as_str() == "2.0 MB"));

        let mut failed_pkg = done_pkg.clone();
        failed_pkg.status = PackageStatus::Failed;
        let failed_finished = rows::finished_row(&failed_pkg, false);
        let mut failed_labels = Vec::new();
        collect_descendants::<gtk::Label>(&failed_finished, &mut failed_labels);
        assert!(failed_labels
            .iter()
            .any(|l| l.label().as_str() == "failed" && l.has_css_class("error")));

        // refill_expander / append_expander store tracking for the Running completed drawer.
        let exp = libadwaita::ExpanderRow::new();
        let exp_store = std::cell::RefCell::new(Vec::new());
        rows::refill_expander(&exp, &exp_store, vec![rows::finished_row(&done_pkg, true)]);
        assert_eq!(exp_store.borrow().len(), 1);
        rows::append_expander(&exp, &exp_store, vec![rows::finished_row(&failed_pkg, true)]);
        assert_eq!(exp_store.borrow().len(), 2);
        rows::refill_expander(&exp, &exp_store, std::iter::empty());
        assert!(exp_store.borrow().is_empty());
    }

    fn verify_dialogs_widgets() {
        use super::super::dialogs;
        use fedora_updater::presenter::{stale_update_dialog, stop_update_dialog};
        use gtk::prelude::*;
        use libadwaita::prelude::*;
        use std::cell::Cell;
        use std::rc::Rc;

        // 1) Stale update AlertDialog properties & response wiring.
        let stale = stale_update_dialog();
        let confirmed = Rc::new(Cell::new(0usize));
        let confirmed_cb = confirmed.clone();
        let stale_dlg = dialogs::build_confirm_dialog(stale, move || {
            confirmed_cb.set(confirmed_cb.get() + 1);
        });
        assert_eq!(stale_dlg.heading().as_deref(), Some("Refresh Update List?"));
        assert_eq!(
            stale_dlg.body().as_str(),
            "This list is more than a day old. Refresh it before applying these updates."
        );
        assert!(stale_dlg.has_response("no"));
        assert!(stale_dlg.has_response("yes"));
        assert_eq!(stale_dlg.response_label("no").as_str(), "_Cancel");
        assert_eq!(stale_dlg.response_label("yes").as_str(), "_Refresh");
        assert_eq!(stale_dlg.default_response().as_deref(), Some("yes"));
        assert_eq!(stale_dlg.close_response().as_str(), "no");
        assert_eq!(
            stale_dlg.response_appearance("yes"),
            libadwaita::ResponseAppearance::Suggested
        );
        stale_dlg.emit_by_name::<()>("response", &[&"no"]);
        assert_eq!(confirmed.get(), 0, "cancel must not trigger confirm callback");
        stale_dlg.emit_by_name::<()>("response", &[&"yes"]);
        assert_eq!(confirmed.get(), 1, "confirm response must invoke callback once");

        // 2) Stop update AlertDialog properties & destructive appearance.
        let stop = stop_update_dialog();
        let stopped = Rc::new(Cell::new(0usize));
        let stopped_cb = stopped.clone();
        let stop_dlg = dialogs::build_confirm_dialog(stop, move || {
            stopped_cb.set(stopped_cb.get() + 1);
        });
        assert_eq!(stop_dlg.heading().as_deref(), Some("Stop This Update?"));
        assert!(stop_dlg.body().contains("package database"));
        assert_eq!(stop_dlg.default_response().as_deref(), Some("wait"));
        assert_eq!(stop_dlg.close_response().as_str(), "wait");
        assert_eq!(
            stop_dlg.response_appearance("stop"),
            libadwaita::ResponseAppearance::Destructive
        );
        stop_dlg.emit_by_name::<()>("response", &[&"wait"]);
        assert_eq!(stopped.get(), 0);
        stop_dlg.emit_by_name::<()>("response", &[&"stop"]);
        assert_eq!(stopped.get(), 1);

        // 3) Release-upgrade dialog & copyable command_row without trailing newline.
        let (upgrade_dlg, cmd_rows) = dialogs::build_upgrade_dialog(45);
        assert_eq!(upgrade_dlg.title().as_str(), "Upgrade from the terminal");
        assert_eq!(upgrade_dlg.content_width(), 560);
        assert!(upgrade_dlg.follows_content_size());
        assert_eq!(cmd_rows.len(), 2);

        let expected_cmds = [
            (
                "sudo dnf system-upgrade download --releasever=45",
                "Copy download command",
            ),
            ("sudo dnf system-upgrade reboot", "Copy reboot command"),
        ];
        for (row, (expected_cmd, expected_tip)) in cmd_rows.iter().zip(expected_cmds) {
            assert!(row.has_css_class("upgrade-command"));
            let mut labels = Vec::new();
            collect_descendants::<gtk::Label>(row, &mut labels);
            let cmd_label = labels
                .iter()
                .find(|l| l.has_css_class("monospace"))
                .expect("command label");
            assert_eq!(cmd_label.label().as_str(), expected_cmd);
            assert!(
                !cmd_label.label().ends_with('\n'),
                "copy command must not end in newline"
            );
            assert!(cmd_label.is_selectable());
            assert!(!cmd_label.can_focus());

            let mut buttons = Vec::new();
            collect_descendants::<gtk::Button>(row, &mut buttons);
            assert_eq!(buttons.len(), 1);
            assert_eq!(buttons[0].tooltip_text().as_deref(), Some(expected_tip));
        }

        // Direct command_row strip check.
        let single_row = dialogs::command_row("sudo dnf --help", "Copy help");
        let mut single_labels = Vec::new();
        collect_descendants::<gtk::Label>(&single_row, &mut single_labels);
        assert_eq!(single_labels[0].label().as_str(), "sudo dnf --help");

        // 4) Report an Issue dialog, live diagnostics, and copy button feedback.
        let widgets = super::Widgets::for_test();
        widgets.native_dnf_available.set(true);
        widgets.native_fwupd_available.set(true);
        let state = fedora_updater::state::AppState::default();
        let mut console = fedora_updater::console::ConsoleBuffer::new(100);
        console.push_committed_tagged("orchestrator", "── Fedora Updater v0.6.0 · Check ──");
        let live_diag = super::build_live_issue_diagnostics(&widgets, &state, &console);
        assert!(live_diag.contains(&format!("v{}", fedora_updater::APP_VERSION)));
        assert!(live_diag.contains("DNF: dnf5daemon D-Bus"));
        assert!(live_diag.contains("Activity Log: 1 line"));

        let report = dialogs::build_report_issue_dialog(&live_diag);
        assert_eq!(report.dialog.title().as_str(), "Report an Issue");
        assert_eq!(report.dialog.content_width(), 580);
        assert!(report.dialog.follows_content_size());
        assert_eq!(report.diagnostics_text, live_diag);
        assert_eq!(
            report.github_row.subtitle().as_deref(),
            Some(fedora_updater::presenter::GITHUB_NEW_ISSUE_URL)
        );
        let mut report_views = Vec::new();
        if let Some(child) = report.dialog.child() {
            collect_descendants::<gtk::TextView>(&child, &mut report_views);
        }
        assert_eq!(report_views.len(), 1);
        let buf = report_views[0].buffer();
        let shown_text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
        assert_eq!(shown_text.as_str(), live_diag.as_str());

        report.copy_diagnostics_btn.emit_clicked();
        assert_eq!(
            report.copy_diagnostics_btn.tooltip_text().as_deref(),
            Some("Copied to clipboard")
        );
        report.copy_url_btn.emit_clicked();
        assert_eq!(
            report.copy_url_btn.tooltip_text().as_deref(),
            Some("Copied")
        );
        report.dialog.present(Some(&widgets.window));
        report.dialog.close();
    }

    fn verify_all_phases_narrow_and_recovery() {
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{
            AuthPurpose, IdleScreen, Package, PackageStatus, RetryAction, RunPass, StageCount,
            Stopwatch, UpdateSource,
        };
        use fedora_updater::state::{reduce, AppState, Event, Phase, RunningState};
        use gtk::prelude::*;
        use libadwaita::prelude::*;

        let widgets = super::Widgets::for_test();
        super::wire_expander(&widgets);
        let console = ConsoleBuffer::new(100);

        // 1) Idle::Fresh + default_widget + Release Upgrade banner (with age, without age, cleared).
        let fresh_with_upgrade = AppState {
            phase: Phase::Idle(IdleScreen::Fresh),
            release_upgrade: Some(45),
            release_age_days: Some(3),
            ..Default::default()
        };
        super::render(&fresh_with_upgrade, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("idle"));
        assert_eq!(widgets.idle_page.title().as_str(), "Check for Updates");
        assert_eq!(widgets.idle_btn.label().as_deref(), Some("Check for Updates"));
        assert!(widgets.idle_btn.has_css_class("suggested-action"));
        assert!(widgets.idle_btn.has_css_class("pill"));
        assert!(!widgets.idle_log.get_visible());
        assert!(widgets.focus_idle_check.get());
        assert_eq!(
            widgets.window.default_widget().as_ref(),
            Some(widgets.idle_btn.upcast_ref()),
            "Fresh idle must arm default_widget on Check CTA"
        );
        assert!(!widgets.header_refresh.get_visible());
        assert!(!widgets.run_stop.get_visible());
        assert!(!widgets.console_sheet.reveals_bottom_bar());
        assert_eq!(
            widgets.sidebar.nav_context_name().as_deref(),
            Some("sources")
        );
        assert!(widgets.sidebar.upgrade_card().root().get_visible());
        assert!(widgets
            .sidebar
            .upgrade_card()
            .title()
            .label()
            .contains("Fedora Linux 45"));
        assert!(widgets.sidebar.upgrade_card().age().get_visible());
        assert!(widgets
            .sidebar
            .upgrade_card()
            .age()
            .label()
            .contains("3 days"));
        assert!(!widgets.idle_upgrade.root().get_visible());

        // Release notice without age hides age label; None hides whole card.
        super::paint_release_upgrade(&widgets, Some(45), None);
        assert!(widgets.sidebar.upgrade_card().root().get_visible());
        assert!(!widgets.sidebar.upgrade_card().age().get_visible());
        super::paint_release_upgrade(&widgets, None, None);
        assert!(!widgets.sidebar.upgrade_card().root().get_visible());

        // 2) Idle::Warning vs Idle::Current (neither arms default_widget nor hides problems).
        let warning_state = AppState {
            phase: Phase::Idle(IdleScreen::Warning {
                title: "Could not check all sources",
                detail: "Some sources could not be checked: dnf check-update failed (exit 1)".into(),
                checked_at: Some("just now".into()),
            }),
            ..Default::default()
        };
        super::render(&warning_state, &console, &widgets);
        assert_eq!(
            widgets.idle_page.title().as_str(),
            "Could not check all sources"
        );
        assert_eq!(
            widgets.idle_page.icon_name().as_deref(),
            Some("dialog-warning-symbolic")
        );
        assert_eq!(widgets.idle_btn.label().as_deref(), Some("Check Again"));
        assert!(widgets.idle_btn.has_css_class("suggested-action"));
        assert!(widgets.idle_log.get_visible());
        assert!(!widgets.focus_idle_check.get());
        assert!(widgets.window.default_widget().is_none());

        let current_state = AppState {
            phase: Phase::Idle(IdleScreen::Current {
                checked_at: "just now".into(),
                detail: None,
            }),
            ..Default::default()
        };
        super::render(&current_state, &console, &widgets);
        assert_eq!(widgets.idle_page.title().as_str(), "System is up to date");
        assert!(widgets.idle_btn.has_css_class("flat"));
        assert!(!widgets.idle_btn.has_css_class("suggested-action"));
        assert!(!widgets.idle_log.get_visible());
        assert!(widgets.window.default_widget().is_none());

        // 3) Authenticating (Apply with packages) -> CancelAuth returns cleanly to Ready.
        let mut dnf_pkg = Package::new_dnf("firefox", "x86_64", "140.0-1.fc44", "updates");
        dnf_pkg.size_bytes = Some(112_000_000);
        let mut auth_apply = AppState {
            phase: Phase::Authenticating {
                purpose: AuthPurpose::Apply,
                packages: vec![dnf_pkg.clone()],
                last_checked: None,
            },
            ..Default::default()
        };
        super::render(&auth_apply, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("auth"));
        assert_eq!(widgets.auth_page.title().as_str(), "Authentication Required");
        assert_eq!(widgets.window_title.title().as_str(), "Fedora Updater");
        assert_eq!(
            widgets.window_title.subtitle().as_str(),
            "Applying updates"
        );
        assert!(widgets.auth_cancel.get_visible());
        assert_eq!(widgets.auth_cancel.label().as_deref(), Some("Cancel"));

        reduce(&mut auth_apply, Event::CancelAuth).expect("CancelAuth returns to Ready");
        assert!(matches!(auth_apply.phase, Phase::Ready { ref packages, .. } if packages.len() == 1));
        super::render(&auth_apply, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("ready"));
        assert_eq!(widgets.ready_queue.total_count(), 1);

        widgets.narrow.set(true);
        super::apply_header_subtitle(&widgets);
        assert_eq!(widgets.window_title.subtitle().as_str(), "");
        widgets.narrow.set(false);
        super::apply_header_subtitle(&widgets);

        // 4) Checking: progress bar, footnote, incoming package list visibility, BottomSheet bottom bar.
        let checking_empty = AppState {
            phase: Phase::Checking {
                packages_so_far: vec![],
                soft_errors: vec![],
                checked_sources: vec![],
            },
            ..Default::default()
        };
        super::render(&checking_empty, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("checking"));
        assert!((widgets.check_progress.fraction() - 0.05).abs() < 1e-6);
        assert_eq!(widgets.check_progress_pct.label().as_str(), "5%");
        assert!(!widgets.check_list_scroll.get_visible());
        assert!(widgets.console_sheet.reveals_bottom_bar());
        assert!(widgets.console_sheet.can_open());
        assert_eq!(
            widgets.detail_view_stack.margin_bottom(),
            widgets.console_sheet.bottom_bar_height(),
            "detail_view_stack margin-bottom must stay bound to console_sheet bottom-bar-height"
        );

        let checking_populated = AppState {
            phase: Phase::Checking {
                packages_so_far: vec![dnf_pkg.clone()],
                soft_errors: vec![],
                checked_sources: vec![UpdateSource::Dnf],
            },
            ..Default::default()
        };
        super::render(&checking_populated, &console, &widgets);
        assert!((widgets.check_progress.fraction() - 0.25).abs() < 1e-6);
        assert_eq!(widgets.check_progress_pct.label().as_str(), "25%");
        assert!(widgets.check_list_scroll.get_visible());
        assert_eq!(widgets.check_queue.total_count(), 1);

        // 5) Ready: clean, pre-install Stop via reducer, soft error, and empty-list sensitivity guard.
        let mut fp_pkg = Package::new_dnf("Steam", "", "1.0.0.82", "flathub");
        fp_pkg.source = UpdateSource::FlatpakSystem;
        fp_pkg.size_bytes = Some(251_000_000);

        let ready_clean = AppState {
            phase: Phase::Ready {
                packages: vec![dnf_pkg.clone(), fp_pkg.clone()],
                soft_errors: vec![],
            },
            ..Default::default()
        };
        super::render(&ready_clean, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("ready"));
        assert!(widgets.header_refresh.get_visible());
        assert!(!widgets.console_sheet.reveals_bottom_bar());
        assert!(!widgets.ready_banner.is_revealed());
        assert!(widgets.ready_update.get_sensitive());
        assert_eq!(widgets.ready_queue.total_count(), 2);
        assert_eq!(widgets.window_title.title().as_str(), "2 Updates Available");
        assert!(widgets.window_title.subtitle().contains("1 system · 1 apps"));

        // Pre-install Stop returns via reducer to Ready with exact Stop banner (NOT "1 source could not be checked").
        let mut stop_download_state = AppState {
            phase: Phase::Running(RunningState::new(vec![dnf_pkg.clone()])),
            ..Default::default()
        };
        reduce(
            &mut stop_download_state,
            Event::StopApply {
                during_transaction: false,
            },
        )
        .expect("pre-install Stop transitions to Ready");
        super::render(&stop_download_state, &console, &widgets);
        assert!(widgets.ready_banner.is_revealed());
        assert_eq!(
            widgets.ready_banner.title().as_str(),
            "Stopped before install. Downloaded packages were not applied."
        );
        assert_eq!(
            widgets.ready_banner.button_label().as_deref(),
            Some("View Log")
        );

        // Ready with backend check error reveals "1 source could not be checked"; empty list disables Update All.
        let ready_err_empty = AppState {
            phase: Phase::Ready {
                packages: vec![],
                soft_errors: vec!["dnf check-update failed (exit 1)".into()],
            },
            ..Default::default()
        };
        super::render(&ready_err_empty, &console, &widgets);
        assert!(widgets.ready_banner.is_revealed());
        assert_eq!(
            widgets.ready_banner.title().as_str(),
            "1 source could not be checked"
        );
        assert!(!widgets.ready_update.get_sensitive());

        // 6) Running: 4-stage breadcrumbs, ProgressRing, 22x22 Gtk.Stack, sidebar pipeline + telemetry, expander user-open, quiet & stall modes.
        let mut p_done = dnf_pkg.clone();
        p_done.status = PackageStatus::Completed;
        let mut p_dl = Package::new_dnf("kernel-core", "x86_64", "7.1.12", "updates");
        p_dl.size_bytes = Some(21 * 1024 * 1024);
        p_dl.status = PackageStatus::Downloading;

        let running_dl = AppState {
            phase: Phase::Running(RunningState {
                packages: vec![p_dl.clone(), fp_pkg.clone()],
                active_index: Some(0),
                overall_progress: 0.5,
                phase_label: "Downloading packages".into(),
                current_source: Some(UpdateSource::Dnf),
                current_name: Some("kernel-core".into()),
                work_progress: Some(0.65),
                pass: RunPass::Download,
                stage: Some(StageCount {
                    current: 1,
                    total: 2,
                }),
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            stopwatch: Some(Stopwatch::start()),
            ..Default::default()
        };
        super::render(&running_dl, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("running"));
        assert!(widgets.run_stop.get_visible());
        assert_eq!(widgets.run_stop.label().as_deref(), Some("Stop"));
        assert!(!widgets.run_stop.has_css_class("destructive-action"));
        assert_eq!(widgets.window_title.title().as_str(), "Downloading");
        assert!(widgets.stage_download.has_css_class("active"));
        assert!(!widgets.stage_prepare.has_css_class("active"));
        assert_eq!(widgets.now_playing_title.label().as_str(), "kernel-core");
        assert_eq!(widgets.progress_ring.label_text(), "65%");
        assert_eq!(
            widgets.now_playing_status_stack.transition_type(),
            gtk::StackTransitionType::Crossfade
        );
        assert_eq!(
            widgets.now_playing_status_stack.transition_duration(),
            150
        );
        assert_eq!(
            widgets.now_playing_status_stack.visible_child_name().as_deref(),
            Some("status")
        );
        assert!(widgets.now_playing_size.get_visible());
        assert_eq!(widgets.now_playing_size.label().as_str(), "21 MB");
        assert_eq!(widgets.run_queue.total_count(), 2);
        assert!(!widgets.run_completed_group.get_visible());
        assert_eq!(
            widgets.sidebar.nav_context_name().as_deref(),
            Some("pipeline")
        );
        assert_eq!(
            widgets.sidebar.pipeline_status_texts(),
            vec!["0/1".to_string(), "Queued".to_string()]
        );
        assert_eq!(
            widgets.sidebar.pipeline_categories(),
            vec![
                fedora_updater::model::SourceCategory::System,
                fedora_updater::model::SourceCategory::Apps,
            ]
        );
        assert!(!widgets.sidebar.sparkline_card().get_visible());

        // Prepare stage breadcrumb transition.
        let running_prepare = AppState {
            phase: Phase::Running(RunningState {
                packages: vec![p_dl.clone(), fp_pkg.clone()],
                active_index: Some(0),
                overall_progress: 0.5,
                phase_label: "Running transaction".into(),
                current_source: Some(UpdateSource::Dnf),
                current_name: Some("kernel-core".into()),
                work_progress: Some(0.9),
                pass: RunPass::Download,
                stage: None,
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            ..Default::default()
        };
        super::render(&running_prepare, &console, &widgets);
        assert!(widgets.stage_download.has_css_class("done"));
        assert_eq!(widgets.stage_download.label().as_str(), "Download ✓");
        assert!(widgets.stage_prepare.has_css_class("active"));

        // Switch to Apply pass with 1 completed row, expand run_completed, then advance to Verifying + add a 2nd completed row.
        let mut p_inst = p_dl.clone();
        p_inst.status = PackageStatus::Installing;
        let running_apply_1 = RunningState {
            packages: vec![p_done.clone(), p_inst.clone(), fp_pkg.clone()],
            active_index: Some(1),
            overall_progress: 0.33,
            phase_label: "Installing".into(),
            current_source: Some(UpdateSource::Dnf),
            current_name: Some("kernel-core".into()),
            work_progress: Some(0.4),
            pass: RunPass::Apply,
            stage: None,
            needs_reboot: false,
            failed_sources: vec![],
            failure_reasons: vec![],
        };
        let state_apply_1 = AppState {
            phase: Phase::Running(running_apply_1.clone()),
            ..Default::default()
        };
        super::render(&state_apply_1, &console, &widgets);
        assert_eq!(widgets.run_stop.label().as_deref(), Some("Stop…"));
        assert!(widgets.run_stop.has_css_class("destructive-action"));
        assert_eq!(widgets.window_title.title().as_str(), "Applying");
        assert!(widgets.stage_download.has_css_class("done"));
        assert!(widgets.stage_prepare.has_css_class("done"));
        assert!(widgets.stage_install.has_css_class("active"));
        assert!(!widgets.stage_verify.has_css_class("active"));
        assert!(widgets.run_completed_group.get_visible());
        assert_eq!(widgets.run_completed.title().as_str(), "1 completed");
        assert!(!widgets.run_completed.is_expanded());

        // Simulate user opening the completed expander; subsequent re-render must preserve it + append row.
        widgets.run_completed.set_expanded(true);
        assert!(widgets.run_completed_user_open.get());

        let mut p_inst_done = p_inst.clone();
        p_inst_done.status = PackageStatus::Completed;
        let mut fp_active = fp_pkg.clone();
        fp_active.status = PackageStatus::Installing;
        let state_apply_2 = AppState {
            phase: Phase::Running(RunningState {
                packages: vec![p_done.clone(), p_inst_done, fp_active],
                active_index: Some(2),
                overall_progress: 0.66,
                phase_label: "Verifying".into(),
                current_source: Some(UpdateSource::FlatpakSystem),
                current_name: Some("Steam".into()),
                work_progress: None,
                pass: RunPass::Apply,
                stage: None,
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            ..Default::default()
        };
        super::render(&state_apply_2, &console, &widgets);
        assert_eq!(widgets.window_title.title().as_str(), "Verifying");
        assert!(widgets.stage_install.has_css_class("done"));
        assert!(widgets.stage_verify.has_css_class("active"));
        assert_eq!(
            widgets.now_playing_status_stack.visible_child_name().as_deref(),
            Some("spinner")
        );
        assert_eq!(
            widgets.sidebar.pipeline_status_texts(),
            vec!["2/2 ✓".to_string(), "0/1".to_string()]
        );
        assert_eq!(widgets.run_completed.title().as_str(), "2 completed");
        assert!(
            widgets.run_completed.is_expanded(),
            "user-expanded completed drawer must stay open across updates"
        );
        assert_eq!(widgets.run_completed_rows.borrow().len(), 2);

        // Deterministic quiet telemetry: <15s ETA -> >=15s ETA suppressed -> 5s at_full_item -> 120s GNOME Software stall banner.
        super::paint_quiet_chrome_with(
            &running_apply_1,
            "System · 1 of 3 done",
            20,
            6,
            &widgets,
            Some("Downloading kernel-core — 21 MB and rising"),
            false,
        );
        assert_eq!(
            widgets.now_playing_status_stack.visible_child_name().as_deref(),
            Some("spinner")
        );
        assert!(!widgets.run_stall.is_revealed());
        assert_eq!(widgets.sidebar.telemetry_elapsed_text(), "20s");
        assert_eq!(
            widgets.sidebar.telemetry_eta_text().as_deref(),
            Some("Downloading kernel-core — 21 MB and rising")
        );
        assert!(widgets
            .window_title
            .subtitle()
            .contains("Downloading kernel-core — 21 MB and rising"));

        // 15s quiet hides unreliable ETA in both header and sidebar.
        super::paint_quiet_chrome_with(
            &running_apply_1,
            "System · 1 of 3 done",
            70,
            15,
            &widgets,
            None,
            false,
        );
        assert!(widgets.sidebar.telemetry_eta_text().is_none());
        assert_eq!(widgets.sidebar.telemetry_elapsed_text(), "1m 10s");
        assert_eq!(
            widgets.now_playing_status_stack.visible_child_name().as_deref(),
            Some("status")
        );

        // 5s with at_full_item switches fixed 22x22 stack to spinner without layout shift.
        let mut full_running = running_apply_1.clone();
        full_running.work_progress = Some(1.0);
        super::paint_quiet_chrome_with(
            &full_running,
            "System · 1 of 3 done",
            25,
            5,
            &widgets,
            None,
            false,
        );
        assert_eq!(
            widgets.now_playing_status_stack.visible_child_name().as_deref(),
            Some("spinner")
        );

        // 120s quiet + dnf5daemon-server running surfaces exact GNOME Software stall banner.
        super::paint_quiet_chrome_with(
            &running_apply_1,
            "System · 1 of 3 done",
            200,
            180,
            &widgets,
            None,
            true,
        );
        assert!(widgets.run_stall.is_revealed());
        assert_eq!(
            widgets.run_stall.title().as_str(),
            "No output for 3 minutes. Waiting on GNOME Software."
        );
        assert_eq!(
            widgets.sidebar.telemetry_eta_text().as_deref(),
            Some("Waiting on dnf")
        );

        // 7) Done: all 4 sub-cases + sole suggested-action invariant + Failed-first sort.
        let done_clean = AppState {
            phase: Phase::Done {
                packages: vec![p_done.clone()],
                duration: "45s".into(),
                needs_reboot: false,
                failed: 0,
                failure_reasons: vec![],
            },
            ..Default::default()
        };
        super::render(&done_clean, &console, &widgets);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("done"));
        assert!(!widgets.run_stall.is_revealed());
        assert!(!widgets.console_sheet.reveals_bottom_bar());
        assert_eq!(
            widgets.sidebar.nav_context_name().as_deref(),
            Some("sources")
        );
        assert!(widgets.done_summary_clamp.get_visible());
        assert_eq!(
            widgets.done_summary_detail.label().as_str(),
            "1 update installed in 45s. No restart needed."
        );
        assert!(!widgets.done_reboot_clamp.get_visible());
        assert!(!widgets.done_problem_banner.is_revealed());
        assert!(!widgets.done_retry_btn.get_visible());
        assert!(widgets.done_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_retry_btn.has_css_class("suggested-action"));
        assert_eq!(widgets.done_installed_heading.label().as_str(), "Installed");

        let mut kernel_done = Package::new_dnf("kernel", "x86_64", "7.1.12", "updates");
        kernel_done.status = PackageStatus::Completed;
        let done_reboot = AppState {
            phase: Phase::Done {
                packages: vec![kernel_done.clone(), p_done.clone()],
                duration: "2m 10s".into(),
                needs_reboot: true,
                failed: 0,
                failure_reasons: vec![],
            },
            ..Default::default()
        };
        super::render(&done_reboot, &console, &widgets);
        assert!(!widgets.done_summary_clamp.get_visible());
        assert!(widgets.done_reboot_clamp.get_visible());
        assert_eq!(
            widgets.done_reboot_detail.label().as_str(),
            "kernel requires a restart to take effect."
        );
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_retry_btn.has_css_class("suggested-action"));

        // Partial Done (no reboot): Failed package listed BEFORE Completed package + sole suggested Check Again.
        let mut dnf_failed = Package::new_dnf("kernel", "x86_64", "7.1.12", "updates");
        dnf_failed.status = PackageStatus::Failed;
        let done_partial = AppState {
            phase: Phase::Done {
                packages: vec![p_done.clone(), dnf_failed.clone()],
                duration: "4s".into(),
                needs_reboot: false,
                failed: 1,
                failure_reasons: vec!["System: RPM database is locked".into()],
            },
            ..Default::default()
        };
        super::render(&done_partial, &console, &widgets);
        assert_eq!(widgets.done_installed_heading.label().as_str(), "Finished");
        assert!(!widgets.done_summary_clamp.get_visible());
        assert!(!widgets.done_reboot_clamp.get_visible());
        assert!(widgets.done_problem_banner.is_revealed());
        assert!(widgets
            .done_problem_banner
            .title()
            .contains("RPM database is locked"));
        assert!(widgets.done_retry_btn.get_visible());
        assert!(widgets.done_retry_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert_eq!(
            widgets.done_queue.filtered_ids(),
            vec![dnf_failed.id.clone(), p_done.id.clone()]
        );

        let done_partial_reboot = AppState {
            phase: Phase::Done {
                packages: vec![dnf_failed],
                duration: "4s".into(),
                needs_reboot: true,
                failed: 1,
                failure_reasons: vec!["Firmware: battery too low".into()],
            },
            ..Default::default()
        };
        super::render(&done_partial_reboot, &console, &widgets);
        assert!(!widgets.done_summary_clamp.get_visible());
        assert!(widgets.done_reboot_clamp.get_visible());
        assert!(widgets.done_problem_banner.is_revealed());
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(widgets.done_retry_btn.get_visible());
        assert!(!widgets.done_retry_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_btn.has_css_class("suggested-action"));

        // Post-install source error with 0 failed packages (e.g. scriptlet error after glibc completed):
        // must reveal problem banner, hide clean "No restart needed" card, show reboot card, and
        // show Check Again button.
        let mut glibc_done = Package::new_dnf("glibc", "x86_64", "2.43-10.fc44", "updates");
        glibc_done.status = PackageStatus::Completed;
        let done_post_scriptlet = AppState {
            phase: Phase::Done {
                packages: vec![glibc_done],
                duration: "24s".into(),
                needs_reboot: true,
                failed: 0,
                failure_reasons: vec![
                    "System: Scriptlet error (triggerin, exit 1) for systemd".into()
                ],
            },
            ..Default::default()
        };
        super::render(&done_post_scriptlet, &console, &widgets);
        assert_eq!(
            widgets.window_title.title().as_str(),
            "Updates Finished With Problems"
        );
        assert!(widgets.done_problem_banner.is_revealed());
        assert!(widgets
            .done_problem_banner
            .title()
            .contains("Scriptlet error"));
        assert!(!widgets.done_summary_clamp.get_visible());
        assert!(widgets.done_reboot_clamp.get_visible());
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(widgets.done_retry_btn.get_visible());
        assert_eq!(widgets.done_installed_heading.label().as_str(), "Installed");

        // 8) Failed: RetryAction labels (CheckAgain / RetryApply / Reboot) + retry_apply_packages resume.
        for (retry, expected_btn) in [
            (RetryAction::CheckAgain, "Check Again"),
            (RetryAction::RetryApply, "Retry Update"),
            (RetryAction::Reboot, "Restart"),
        ] {
            let failed_state = AppState {
                phase: Phase::Failed {
                    title: "Failure title".into(),
                    detail: "Failure detail".into(),
                    retry,
                },
                retry_apply_packages: if retry == RetryAction::RetryApply {
                    vec![dnf_pkg.clone()]
                } else {
                    vec![]
                },
                ..Default::default()
            };
            super::render(&failed_state, &console, &widgets);
            assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("failed"));
            assert_eq!(widgets.fail_page.title().as_str(), "Failure title");
            assert_eq!(
                widgets.fail_page.description().as_deref(),
                Some("Failure detail")
            );
            assert_eq!(widgets.fail_retry.label().as_deref(), Some(expected_btn));
        }

        let mut retry_flow = AppState {
            phase: Phase::Authenticating {
                purpose: AuthPurpose::Apply,
                packages: vec![dnf_pkg.clone()],
                last_checked: None,
            },
            ..Default::default()
        };
        reduce(
            &mut retry_flow,
            Event::Fail {
                title: "Authorization Failed".into(),
                detail: "Dismissed".into(),
                retry: RetryAction::RetryApply,
            },
        )
        .expect("Fail(RetryApply)");
        assert_eq!(retry_flow.retry_apply_packages.len(), 1);
        reduce(&mut retry_flow, Event::StartApply).expect("StartApply resumes retry_apply_packages");
        assert!(matches!(
            retry_flow.phase,
            Phase::Authenticating {
                purpose: AuthPurpose::Apply,
                ref packages,
                ..
            } if packages.len() == 1
        ));

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_console_drawer_and_deltas() {
        use fedora_updater::console::ConsoleBuffer;
        use gtk::prelude::*;
        use std::cell::RefCell;
        use std::rc::Rc;

        let widgets = super::Widgets::for_test();
        let console = Rc::new(RefCell::new(ConsoleBuffer::new(3)));
        super::wire_console(&widgets, &console);
        super::sync_console_drawer(&widgets, true);
        assert!(widgets.console_sheet.reveals_bottom_bar());
        assert!(widgets.console_sheet.can_open());
        widgets.window.present();
        let ctx = glib::MainContext::default();
        for _ in 0..40 {
            while ctx.pending() {
                ctx.iteration(false);
            }
            if widgets.console_sheet.bottom_bar_height() > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            widgets.console_sheet.bottom_bar_height() > 0,
            "revealed console bottom bar must allocate positive height"
        );
        assert_eq!(
            widgets.detail_view_stack.margin_bottom(),
            widgets.console_sheet.bottom_bar_height(),
            "detail_view_stack margin-bottom must stay bound to console_sheet bottom-bar-height"
        );

        // Log lines while collapsed update console_line preview; opening BottomSheet populates console_full.
        super::record_console_output(&console, &widgets, "dnf", "Loading metadata", false);
        super::record_console_output(&console, &widgets, "dnf", "[1/2] pkg 10%", true);
        assert!(!widgets.console_sheet.is_open());
        assert_eq!(widgets.console_line.label().as_str(), "[dnf] [1/2] pkg 10%");
        assert_eq!(
            widgets.console_chevron.icon_name().as_deref(),
            Some("pan-end-symbolic")
        );

        widgets.console_toggle.emit_clicked();
        assert!(widgets.console_sheet.is_open());
        assert_eq!(
            widgets.console_chevron.icon_name().as_deref(),
            Some("pan-down-symbolic")
        );
        let buf = widgets.console_full.buffer();
        let text = || {
            let b = widgets.console_full.buffer();
            b.text(&b.start_iter(), &b.end_iter(), false).to_string()
        };
        assert_eq!(text(), console.borrow().full_text());

        // ReplacedLast live draw while open.
        super::record_console_output(&console, &widgets, "dnf", "[1/2] pkg 50%", true);
        assert_eq!(text(), console.borrow().full_text());
        assert!(!text().contains("10%"));

        // Appended + TrimmedAndAppended ring eviction while open stay exact with ConsoleBuffer.
        super::record_console_output(&console, &widgets, "dnf", "[1/2] pkg 100%", false);
        assert_eq!(text(), console.borrow().full_text());
        super::record_console_output(&console, &widgets, "dnf", "Complete!", false);
        assert_eq!(text(), console.borrow().full_text());
        super::record_console_output(&console, &widgets, "fwupd", "Done fw", false);
        assert_eq!(text(), console.borrow().full_text());
        assert!(!text().contains("Loading metadata"));
        assert_eq!(buf.line_count(), 3);

        widgets.console_close_btn.emit_clicked();
        assert!(!widgets.console_sheet.is_open());
        assert_eq!(
            widgets.console_chevron.icon_name().as_deref(),
            Some("pan-end-symbolic")
        );

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_handle_worker_full_replay() {
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{Package, PackageStatus, UpdateSource};
        use fedora_updater::orchestrator::WorkerMsg;
        use fedora_updater::state::{AppState, Event};
        use gtk::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use std::time::SystemTime;

        let widgets = super::Widgets::for_test();
        let console = Rc::new(RefCell::new(ConsoleBuffer::new(100)));
        let state = Rc::new(RefCell::new(AppState::default()));
        super::wire_console(&widgets, &console);
        super::wire_expander(&widgets);

        let dnf_pkg = Package::new_dnf("kernel-core", "x86_64", "7.1.12-200.fc44", "updates");
        let fp_pkg = {
            let mut p = Package::new_dnf("Signal", "", "7.50.0", "flathub");
            p.source = UpdateSource::FlatpakUser;
            p
        };

        let auto_apply_calls = Rc::new(Cell::new(0usize));
        let release_lookup_calls = Rc::new(Cell::new(0usize));
        let reboot_preflight_calls = Rc::new(Cell::new(0usize));

        let feed = |msg: WorkerMsg| {
            let aa = auto_apply_calls.clone();
            let rl = release_lookup_calls.clone();
            let rp = reboot_preflight_calls.clone();
            super::handle_worker_with(
                &state,
                &console,
                &widgets,
                msg,
                move || aa.set(aa.get() + 1),
                move || rl.set(rl.get() + 1),
                move || rp.set(rp.get() + 1),
            );
        };

        // Normal check + apply replay through handle_worker_with with zero RefCell panics.
        super::dispatch(&state, &console, &widgets, Event::StartCheck { then_apply: false }, false)
            .expect("StartCheck");
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("auth"));

        feed(WorkerMsg::SessionStarted);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("checking"));

        widgets.console_toggle.emit_clicked();
        feed(WorkerMsg::ConsoleDraw {
            tag: "dnf".into(),
            text: "Downloading repodata 40%".into(),
        });
        assert_eq!(
            widgets.console_line.label().as_str(),
            "[dnf] Downloading repodata 40%"
        );
        feed(WorkerMsg::ConsoleLine {
            tag: "dnf".into(),
            text: "Repositories loaded.".into(),
        });
        assert!(console.borrow().full_text().contains("Repositories loaded."));

        feed(WorkerMsg::Event(Event::BackendCheckDone {
            source: UpdateSource::Dnf,
            packages: vec![dnf_pkg.clone()],
            soft_error: None,
        }));
        assert_eq!(widgets.check_queue.total_count(), 1);
        feed(WorkerMsg::Event(Event::BackendCheckDone {
            source: UpdateSource::FlatpakUser,
            packages: vec![fp_pkg.clone()],
            soft_error: None,
        }));
        feed(WorkerMsg::Event(Event::BackendCheckDone {
            source: UpdateSource::FlatpakSystem,
            packages: vec![],
            soft_error: None,
        }));
        feed(WorkerMsg::Event(Event::BackendCheckDone {
            source: UpdateSource::Firmware,
            packages: vec![],
            soft_error: None,
        }));

        feed(WorkerMsg::Event(Event::CheckComplete {
            packages: vec![dnf_pkg.clone(), fp_pkg.clone()],
            soft_errors: vec![],
            listed_at: SystemTime::UNIX_EPOCH,
        }));
        assert_eq!(release_lookup_calls.get(), 1);
        assert_eq!(auto_apply_calls.get(), 0);
        assert!(widgets.notification_sent.get());
        super::withdraw_completion_notification(&widgets);
        assert!(!widgets.notification_sent.get());
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("ready"));
        assert_eq!(widgets.ready_queue.total_count(), 2);

        // Apply flow via handle_worker_with.
        super::dispatch(&state, &console, &widgets, Event::StartApply, false).expect("StartApply");
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("auth"));
        feed(WorkerMsg::SessionStarted);
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("running"));

        feed(WorkerMsg::Event(Event::ApplyProgress {
            source: UpdateSource::Dnf,
            package_hint: Some("kernel-core".into()),
            status_hint: Some(PackageStatus::Installing),
            progress: Some(0.5),
            phase_label: "Installing".into(),
            stage_current: Some(1),
            stage_total: Some(1),
        }));
        assert_eq!(widgets.now_playing_title.label().as_str(), "kernel-core");
        assert_eq!(widgets.run_stop.label().as_deref(), Some("Stop…"));

        feed(WorkerMsg::Event(Event::BackendApplyDone {
            source: UpdateSource::Dnf,
            success: true,
            needs_reboot: true,
            error: None,
        }));
        feed(WorkerMsg::Event(Event::BackendApplyDone {
            source: UpdateSource::FlatpakUser,
            success: true,
            needs_reboot: false,
            error: None,
        }));
        feed(WorkerMsg::Event(Event::ApplyComplete { needs_reboot: true }));
        assert_eq!(reboot_preflight_calls.get(), 1);
        assert!(widgets.notification_sent.get());
        assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("done"));
        assert!(widgets.done_reboot_clamp.get_visible());
        assert!(widgets.done_reboot_detail.label().contains("kernel-core"));
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert_eq!(widgets.done_queue.total_count(), 2);

        // Live reboot readiness transitions through apply_reboot_probe:
        // 1) Initial Recommended state: amber .reboot-card, system-reboot-symbolic, enabled suggested-action.
        assert!(widgets.done_reboot_card.has_css_class("reboot-card"));
        assert!(!widgets.done_reboot_card.has_css_class("reboot-card-ready"));
        assert_eq!(
            widgets
                .done_reboot_leading_stack
                .visible_child_name()
                .as_deref(),
            Some("icon")
        );
        assert_eq!(
            widgets.done_reboot_icon.icon_name().as_deref(),
            Some("system-reboot-symbolic")
        );
        assert!(widgets.done_reboot_icon.has_css_class("warning"));
        assert_eq!(
            widgets.done_reboot_title.label().as_str(),
            "Restart Recommended"
        );
        assert!(widgets.done_reboot_btn.is_sensitive());
        assert!(!widgets.done_reboot_cancel_btn.get_visible());

        // 2) Active shutdown blocker -> Waiting: amber .reboot-card, live spinner, disabled button.
        super::withdraw_completion_notification(&widgets);
        let steam_blocker = fedora_updater::backend::logind::ShutdownInhibitor {
            what: "shutdown".into(),
            who: "Steam".into(),
            why: "Finishing cloud sync".into(),
            mode: "block".into(),
            uid: 1000,
            pid: 42,
        };
        let akmods_blocker = fedora_updater::backend::logind::ShutdownInhibitor {
            what: "idle:sleep:shutdown".into(),
            who: "akmods".into(),
            why: "Akmods Transaction running".into(),
            mode: "block".into(),
            uid: 0,
            pid: 88,
        };
        super::apply_reboot_probe(
            &state,
            &console,
            &widgets,
            fedora_updater::backend::logind::RebootProbe::Preflight(
                fedora_updater::backend::logind::RebootPreflight::from_raw(
                    "challenge",
                    vec![akmods_blocker.clone(), steam_blocker.clone()],
                ),
            ),
            |_| panic!("manual mode must not auto-reboot"),
        );
        assert!(widgets.done_reboot_card.has_css_class("reboot-card"));
        assert!(!widgets.done_reboot_card.has_css_class("reboot-card-ready"));
        assert_eq!(
            widgets
                .done_reboot_leading_stack
                .visible_child_name()
                .as_deref(),
            Some("spinner")
        );
        assert_eq!(
            widgets.done_reboot_title.label().as_str(),
            "Waiting to Restart"
        );
        assert!(widgets.done_reboot_detail.label().contains("akmods"));
        assert!(widgets.done_reboot_detail.label().contains("Steam"));
        assert!(widgets
            .done_reboot_detail
            .label()
            .contains("Finishing cloud sync"));
        assert!(widgets.done_reboot_btn.get_visible());
        assert!(!widgets.done_reboot_btn.is_sensitive());
        assert!(!widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(!widgets.done_reboot_cancel_btn.get_visible());
        assert!(!widgets.notification_sent.get());

        // 3) Blocker clears (Waiting -> Ready): green .reboot-card-ready, object-select-symbolic + success,
        // Restart Now re-enabled (suggested-action), and unfocused desktop notification fires.
        super::apply_reboot_probe(
            &state,
            &console,
            &widgets,
            fedora_updater::backend::logind::RebootProbe::Preflight(
                fedora_updater::backend::logind::RebootPreflight::from_raw("yes", vec![]),
            ),
            |_| panic!("manual mode must not auto-reboot"),
        );
        assert!(!widgets.done_reboot_card.has_css_class("reboot-card"));
        assert!(widgets.done_reboot_card.has_css_class("reboot-card-ready"));
        assert_eq!(
            widgets
                .done_reboot_leading_stack
                .visible_child_name()
                .as_deref(),
            Some("icon")
        );
        assert_eq!(
            widgets.done_reboot_icon.icon_name().as_deref(),
            Some("object-select-symbolic")
        );
        assert!(widgets.done_reboot_icon.has_css_class("success"));
        assert!(!widgets.done_reboot_icon.has_css_class("warning"));
        assert_eq!(
            widgets.done_reboot_title.label().as_str(),
            "Ready to Restart"
        );
        assert!(widgets.done_reboot_btn.is_sensitive());
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
        assert!(widgets.notification_sent.get());
        assert_eq!(
            widgets.last_notification_title.borrow().as_deref(),
            Some("Ready to Restart")
        );

        // 4) Disallowed (CanReboot = "no"): no spinner, disabled Restart Now, non-transient detail.
        super::apply_reboot_probe(
            &state,
            &console,
            &widgets,
            fedora_updater::backend::logind::RebootProbe::Preflight(
                fedora_updater::backend::logind::RebootPreflight::from_raw("no", vec![]),
            ),
            |_| panic!("disallowed must not auto-reboot"),
        );
        assert!(widgets.done_reboot_card.has_css_class("reboot-card"));
        assert!(!widgets.done_reboot_card.has_css_class("reboot-card-ready"));
        assert_eq!(
            widgets
                .done_reboot_leading_stack
                .visible_child_name()
                .as_deref(),
            Some("icon")
        );
        assert_eq!(
            widgets.done_reboot_title.label().as_str(),
            "Restart Unavailable"
        );
        assert!(widgets.done_reboot_detail.label().contains("not permitted"));
        assert!(!widgets.done_reboot_btn.is_sensitive());
        assert!(!widgets.done_reboot_btn.has_css_class("suggested-action"));

        // 5) Unavailable logind falls back silently to Recommended (enabled Restart Now).
        super::apply_reboot_probe(
            &state,
            &console,
            &widgets,
            fedora_updater::backend::logind::RebootProbe::Unavailable("no system bus".into()),
            |_| panic!("manual mode must not auto-reboot"),
        );
        assert_eq!(
            widgets.done_reboot_title.label().as_str(),
            "Restart Recommended"
        );
        assert!(widgets.done_reboot_btn.is_sensitive());
        assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));

        // 6) LiveAndReboot deferred auto-reboot + Cancel + auto-trigger on clear.
        widgets.reboot_monitor.borrow_mut().arm_auto_reboot();
        let auto_reboots = Rc::new(Cell::new(0usize));
        {
            let ar = auto_reboots.clone();
            super::apply_reboot_probe(
                &state,
                &console,
                &widgets,
                fedora_updater::backend::logind::RebootProbe::Preflight(
                    fedora_updater::backend::logind::RebootPreflight::from_raw(
                        "challenge",
                        vec![akmods_blocker.clone()],
                    ),
                ),
                move |_| ar.set(ar.get() + 1),
            );
        }
        assert_eq!(auto_reboots.get(), 0);
        assert!(widgets.done_reboot_cancel_btn.get_visible());
        assert!(!widgets.done_reboot_btn.get_visible());
        assert!(widgets
            .done_reboot_detail
            .label()
            .contains("restart automatically"));

        // Cancelling auto-reboot drops back to manual Restart Now (still disabled while blocked).
        assert!(super::cancel_pending_auto_reboot(&state, &console, &widgets));
        assert!(!widgets.done_reboot_cancel_btn.get_visible());
        assert!(widgets.done_reboot_btn.get_visible());
        assert!(!widgets.done_reboot_btn.is_sensitive());

        // Re-arming auto-reboot while blocked and then clearing triggers auto-reboot immediately.
        widgets.reboot_monitor.borrow_mut().arm_auto_reboot();
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(widgets.done_reboot_cancel_btn.get_visible());
        let waited_flag = Rc::new(Cell::new(false));
        {
            let ar = auto_reboots.clone();
            let wf = waited_flag.clone();
            super::apply_reboot_probe(
                &state,
                &console,
                &widgets,
                fedora_updater::backend::logind::RebootProbe::Preflight(
                    fedora_updater::backend::logind::RebootPreflight::from_raw("yes", vec![]),
                ),
                move |waited| {
                    ar.set(ar.get() + 1);
                    wf.set(waited);
                },
            );
        }
        assert_eq!(auto_reboots.get(), 1);
        assert!(waited_flag.get());
        assert!(widgets.done_reboot_card.has_css_class("reboot-card-ready"));

        // Stale refresh replay (then_apply: true) invokes auto-apply callback cleanly on CheckComplete
        // without emitting a premature Ready notification.
        super::withdraw_completion_notification(&widgets);
        super::dispatch(&state, &console, &widgets, Event::ResetToIdle, false)
            .expect("ResetToIdle");
        assert_eq!(
            *widgets.reboot_monitor.borrow(),
            super::RebootMonitorState::default()
        );
        super::dispatch(&state, &console, &widgets, Event::StartCheck { then_apply: true }, false)
            .expect("StartCheck then_apply");
        feed(WorkerMsg::SessionStarted);
        feed(WorkerMsg::Event(Event::CheckComplete {
            packages: vec![dnf_pkg],
            soft_errors: vec![],
            listed_at: SystemTime::UNIX_EPOCH,
        }));
        assert_eq!(auto_apply_calls.get(), 1);
        assert_eq!(release_lookup_calls.get(), 2);
        assert!(!widgets.notification_sent.get());

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_observatory_shell_theme_and_charts() {
        use super::super::sidebar::SourceFilter;
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{AuthPurpose, IdleScreen, Package, RetryAction, RunPass, UpdateSource};
        use fedora_updater::state::{AppState, Phase, RunningState};
        use gtk::prelude::*;
        use std::cell::Cell;
        use std::rc::Rc;

        // 1) All CSS rules in style.css parse with zero errors under GTK4.
        let parse_errors = Rc::new(Cell::new(0usize));
        let provider = gtk::CssProvider::new();
        {
            let parse_errors = parse_errors.clone();
            provider.connect_parsing_error(move |_, section, err| {
                parse_errors.set(parse_errors.get() + 1);
                eprintln!("CSS parse error at {:?}: {err}", section.start_location());
            });
        }
        provider.load_from_string(include_str!("../style.css"));
        assert_eq!(parse_errors.get(), 0, "style.css must parse cleanly in GTK4");

        // 2) StyleManager notify::dark toggles `.is-dark` on ApplicationWindow.
        let widgets = super::Widgets::for_test();
        let state = std::rc::Rc::new(std::cell::RefCell::new(AppState::default()));
        let console_cell = std::rc::Rc::new(std::cell::RefCell::new(ConsoleBuffer::new(100)));
        super::wire_observatory_views(&widgets, &state, &console_cell);
        super::sync_shell_layout(&widgets);
        let style_mgr = libadwaita::StyleManager::default();
        let initial_scheme = style_mgr.color_scheme();
        style_mgr.set_color_scheme(libadwaita::ColorScheme::ForceDark);
        assert!(widgets.window.has_css_class("is-dark"));
        style_mgr.set_color_scheme(libadwaita::ColorScheme::ForceLight);
        assert!(!widgets.window.has_css_class("is-dark"));
        style_mgr.set_color_scheme(initial_scheme);

        let console = ConsoleBuffer::new(100);

        // 3) Dual-mode Workbench <-> Focused Lumen collapse & upgrade card placement.
        let dnf_pkg = Package::new_dnf("firefox", "x86_64", "140.0", "updates");
        let mut fp_pkg = Package::new_dnf("Thunderbird", "", "128.2.0", "flathub");
        fp_pkg.source = UpdateSource::FlatpakUser;
        let mut fw_pkg = Package::new_dnf("UEFI dbx", "", "20241101", "fwupd");
        fw_pkg.source = UpdateSource::Firmware;
        let packages = vec![dnf_pkg.clone(), fp_pkg.clone(), fw_pkg.clone()];

        let idle_upgrade = AppState {
            phase: Phase::Idle(IdleScreen::Fresh),
            release_upgrade: Some(45),
            release_age_days: Some(7),
            ..Default::default()
        };
        super::render(&idle_upgrade, &console, &widgets);
        assert!(!widgets.split_view.is_collapsed());
        assert!(widgets.sidebar_toggle.is_active());
        assert!(widgets.sidebar.upgrade_card().root().get_visible());
        assert!(!widgets.idle_upgrade.root().get_visible());
        assert_eq!(
            widgets.detail_toolbar.top_bar_style(),
            libadwaita::ToolbarStyle::Flat
        );

        // Toggle into Focused "Lumen" mode.
        widgets.sidebar_toggle.set_active(false);
        assert!(!widgets.sidebar_open.get());
        assert!(widgets.split_view.is_collapsed());
        assert!(widgets.split_view.shows_content());
        assert!(!widgets.sidebar.upgrade_card().root().get_visible());
        assert!(widgets.idle_upgrade.root().get_visible());
        assert!(!widgets.ready_upgrade.root().get_visible());
        assert!(!widgets.done_upgrade.root().get_visible());

        // Lumen mode surfaces inline upgrade card inside Ready and Done clamps too.
        let ready_upgrade = AppState {
            phase: Phase::Ready {
                packages: packages.clone(),
                soft_errors: vec![],
            },
            release_upgrade: Some(45),
            ..Default::default()
        };
        super::render(&ready_upgrade, &console, &widgets);
        assert_eq!(
            widgets.detail_toolbar.top_bar_style(),
            libadwaita::ToolbarStyle::Raised
        );
        assert_eq!(
            widgets.detail_toolbar.bottom_bar_style(),
            libadwaita::ToolbarStyle::Raised
        );
        assert_eq!(
            widgets.ready_toolbar.bottom_bar_style(),
            libadwaita::ToolbarStyle::Raised
        );
        assert!(widgets.ready_upgrade.root().get_visible());
        assert!(!widgets.idle_upgrade.root().get_visible());
        assert_eq!(
            widgets.sidebar.count_texts(),
            ("3".into(), "1".into(), "1".into(), "1".into())
        );

        // Phase-2 controls must remain hidden in Phase 1.
        assert!(!widgets.sidebar.view_history_row().get_visible());
        assert!(!widgets.sidebar.sparkline_card().get_visible());
        assert!(!widgets.sidebar.sparkline().widget().get_visible());

        let done_upgrade = AppState {
            phase: Phase::Done {
                packages: packages.clone(),
                duration: "1m".into(),
                needs_reboot: false,
                failed: 0,
                failure_reasons: vec![],
            },
            release_upgrade: Some(45),
            ..Default::default()
        };
        super::render(&done_upgrade, &console, &widgets);
        assert_eq!(
            widgets.done_toolbar.bottom_bar_style(),
            libadwaita::ToolbarStyle::Raised
        );
        assert!(widgets.done_upgrade.root().get_visible());

        // Authenticating & Running hide BOTH sidebar and inline upgrade cards in both modes.
        let auth_upgrade = AppState {
            phase: Phase::Authenticating {
                purpose: AuthPurpose::Apply,
                packages: packages.clone(),
                last_checked: None,
            },
            release_upgrade: Some(45),
            ..Default::default()
        };
        let running_upgrade = AppState {
            phase: Phase::Running(RunningState {
                packages: packages.clone(),
                active_index: Some(0),
                overall_progress: 0.4,
                phase_label: "Installing".into(),
                current_source: Some(UpdateSource::Dnf),
                current_name: Some("firefox".into()),
                work_progress: Some(0.72),
                pass: RunPass::Apply,
                stage: None,
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            release_upgrade: Some(45),
            ..Default::default()
        };
        for st in [&auth_upgrade, &running_upgrade] {
            super::render(st, &console, &widgets);
            assert!(!widgets.sidebar.upgrade_card().root().get_visible());
            assert!(!widgets.idle_upgrade.root().get_visible());
            assert!(!widgets.ready_upgrade.root().get_visible());
            assert!(!widgets.done_upgrade.root().get_visible());
        }

        // ProgressRing reflects Running item fraction and clears outside Running.
        assert!((widgets.progress_ring.displayed_fraction() - 0.72).abs() < 1e-6);
        assert!((widgets.progress_ring.target_fraction() - 0.72).abs() < 1e-6);
        assert_eq!(widgets.progress_ring.label_text(), "72%");

        let failed_state = AppState {
            phase: Phase::Failed {
                title: "Err".into(),
                detail: "Detail".into(),
                retry: RetryAction::CheckAgain,
            },
            release_upgrade: Some(45),
            ..Default::default()
        };
        super::render(&failed_state, &console, &widgets);
        assert_eq!(
            widgets.detail_toolbar.top_bar_style(),
            libadwaita::ToolbarStyle::Flat
        );
        assert_eq!(widgets.progress_ring.displayed_fraction(), 0.0);
        assert_eq!(widgets.progress_ring.label_text(), "");

        // 4) Compact (<= 720px) + Narrow (<= 500px) breakpoint precedence preserves collapse.
        widgets.sidebar_toggle.set_active(true);
        assert!(widgets.sidebar_open.get());
        assert!(!widgets.split_view.is_collapsed());
        assert!(!widgets.inspector_split.is_collapsed());

        widgets.compact.set(true);
        super::sync_shell_layout(&widgets);
        assert!(widgets.split_view.is_collapsed());
        assert!(widgets.inspector_split.is_collapsed());

        // Simulates libadwaita unapplying compact_breakpoint when narrow_breakpoint activates.
        widgets.compact.set(false);
        widgets.narrow.set(true);
        super::sync_shell_layout(&widgets);
        assert!(super::is_compact_viewport(&widgets));
        assert!(widgets.split_view.is_collapsed());
        assert!(widgets.inspector_split.is_collapsed());

        // Widening back restores Workbench mode since sidebar_open remained true.
        widgets.narrow.set(false);
        super::sync_shell_layout(&widgets);
        assert!(!widgets.split_view.is_collapsed());
        assert!(!widgets.inspector_split.is_collapsed());

        // 5) Sidebar source navigation and sparkline scaffold API work cleanly.
        if let Some(apps_row) = widgets.sidebar.sources_list().row_at_index(3) {
            apps_row.activate();
            assert_eq!(
                widgets.sidebar.selected_source(),
                SourceFilter::Category(fedora_updater::model::SourceCategory::Apps)
            );
        }
        widgets
            .sidebar
            .sparkline()
            .push_sample(12.5 * 1024.0 * 1024.0, Some((100, 200)));
        widgets.sidebar.sparkline().clear();

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_queue_inspector_and_activity_log() {
        use super::super::activity_log::LogSourceFilter;
        use super::super::queue_list::{QueueList, QueueRowMode};
        use super::super::sidebar::SourceFilter;
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{
            AdvisoryKind, DetailView, Package, PackageAdvisory, PackageStatus, UpdateSource,
        };
        use fedora_updater::state::{AppState, Phase, RunningState};
        use gtk::prelude::*;
        use std::cell::RefCell;
        use std::rc::Rc;

        let widgets = super::Widgets::for_test();
        let state = Rc::new(RefCell::new(AppState::default()));
        let console = Rc::new(RefCell::new(ConsoleBuffer::new(8_000)));
        super::wire_observatory_views(&widgets, &state, &console);
        super::sync_shell_layout(&widgets);

        // Build representative Fedora packages: kernel (reboot), multi-arch mesa twins,
        // Flatpak with NVIDIA extensions, and firmware without arch/size.
        let mut kernel = Package::new_dnf("kernel", "x86_64", "6.14.11-300.fc44", "updates");
        kernel.old_version = Some("6.14.9-300.fc44".into());
        kernel.size_bytes = Some(98 * 1024 * 1024);

        let mut mesa_32 = Package::new_dnf("mesa-dri-drivers", "i686", "25.0.7", "updates");
        mesa_32.size_bytes = Some(24 * 1024 * 1024);
        let mut mesa_64 = Package::new_dnf("mesa-dri-drivers", "x86_64", "25.0.7", "updates");
        mesa_64.size_bytes = Some(26 * 1024 * 1024);

        let mut thunderbird = Package::new_dnf("Thunderbird", "x86_64", "128.2.0", "flathub");
        thunderbird.id = "flatpak:user:app/org.mozilla.Thunderbird/x86_64/stable".into();
        thunderbird.source = UpdateSource::FlatpakUser;
        thunderbird.size_bytes = Some(94 * 1024 * 1024);
        thunderbird.summary = Some("Manage emails, news feeds, and calendars".into());
        thunderbird.detail =
            "128.2.0 · flathub · user · installs org.freedesktop.Platform.GL.nvidia-570-133-07"
                .into();

        let mut uefi = Package::new_dnf("UEFI dbx", "", "20241101", "LVFS");
        uefi.id = "fwupd:uefi-dbx".into();
        uefi.source = UpdateSource::Firmware;

        // 1) Row widget layout guarantees: 1 source badge, zero trailing duplicate, zero `· System`/`· Apps`, hidden Phase-2 CheckButton.
        let fw_row = QueueList::build_row_for_test(&uefi, QueueRowMode::Review, false, None);
        assert!(!fw_row.check_btn().get_visible());
        assert_eq!(fw_row.source_badge().label().as_str(), "FW");
        assert!(!fw_row.trailing_label().get_visible());
        assert!(!fw_row.subtitle_label().label().contains("· Firmware"));
        assert!(!fw_row.sec_tag().get_visible());
        assert!(!fw_row.reboot_tag().get_visible());

        let kernel_row = QueueList::build_row_for_test(&kernel, QueueRowMode::Review, false, None);
        assert_eq!(kernel_row.name_label().label().as_str(), "kernel");
        assert_eq!(kernel_row.source_badge().label().as_str(), "DNF");
        assert!(kernel_row.reboot_tag().get_visible());
        assert_eq!(kernel_row.reboot_tag().label().as_str(), "Restart");
        assert!(!kernel_row.sec_tag().get_visible());
        assert_eq!(
            kernel_row.subtitle_label().label().as_str(),
            "6.14.9-300.fc44 → 6.14.11-300.fc44"
        );
        assert_eq!(kernel_row.trailing_label().label().as_str(), "98 MB");

        let fp_row = QueueList::build_row_for_test(&thunderbird, QueueRowMode::Review, false, None);
        assert_eq!(fp_row.source_badge().label().as_str(), "FP");
        assert!(fp_row.ext_tag().get_visible());
        assert_eq!(
            fp_row.ext_tag().label().as_str(),
            "+ GL.nvidia-570-133-07"
        );
        assert!(!fp_row.subtitle_label().label().contains("installs"));
        assert!(!fp_row.subtitle_label().label().contains("Apps"));

        // Verify optional Phase-2 CVE micro-tag lights up only when populated.
        let mut with_cve = kernel.clone();
        with_cve.advisories.push(PackageAdvisory {
            id: "FEDORA-2026-1".into(),
            kind: AdvisoryKind::Security,
            severity: Some("Important".into()),
            cves: vec!["CVE-2026-9999".into()],
            bugzillas: vec![],
            description: None,
        });
        let cve_row = QueueList::build_row_for_test(&with_cve, QueueRowMode::Review, false, None);
        assert!(cve_row.sec_tag().get_visible());
        assert_eq!(cve_row.sec_tag().label().as_str(), "CVE-2026-9999");

        // Running row highlights current active row with live progress.
        let mut kernel_dl = kernel.clone();
        kernel_dl.status = PackageStatus::Downloading;
        let run_row =
            QueueList::build_row_for_test(&kernel_dl, QueueRowMode::Running, true, Some(0.65));
        assert!(run_row.root().has_css_class("active"));
        assert_eq!(
            run_row.trailing_label().label().as_str(),
            "Downloading · 65%"
        );

        // 2) Render Ready state and verify in-place `PackageObject` reuse + multi-arch twin distinction.
        *state.borrow_mut() = AppState {
            phase: Phase::Ready {
                packages: vec![
                    kernel.clone(),
                    mesa_32.clone(),
                    mesa_64.clone(),
                    thunderbird.clone(),
                    uefi.clone(),
                ],
                soft_errors: vec![],
            },
            ..Default::default()
        };
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(!widgets.ready_split_update.get_visible());
        assert_eq!(widgets.ready_queue.total_count(), 5);
        assert_eq!(
            widgets.sidebar.count_texts(),
            ("5".into(), "3".into(), "1".into(), "1".into())
        );

        let kernel_ptr_before = widgets
            .ready_queue
            .find_object(&kernel.id)
            .expect("kernel object")
            .as_ptr();
        let mesa32_obj = widgets
            .ready_queue
            .find_object(&mesa_32.id)
            .expect("i686 twin");
        let mesa64_obj = widgets
            .ready_queue
            .find_object(&mesa_64.id)
            .expect("x86_64 twin");
        assert_ne!(mesa32_obj.id(), mesa64_obj.id());

        // Sync again in-place with updated size -> identical PackageObject GObject pointer!
        let mut kernel_updated = kernel.clone();
        kernel_updated.size_bytes = Some(102 * 1024 * 1024);
        widgets
            .ready_queue
            .sync(&[kernel_updated, mesa_32, mesa_64, thunderbird.clone(), uefi.clone()], None, None);
        let kernel_ptr_after = widgets
            .ready_queue
            .find_object(&kernel.id)
            .expect("kernel object after sync")
            .as_ptr();
        assert_eq!(kernel_ptr_before, kernel_ptr_after);

        // 3) Sidebar source filter + Gtk.SearchEntry filtering + empty filter clear.
        widgets
            .sidebar
            .sources_list()
            .row_at_index(3)
            .expect("Apps row")
            .activate();
        assert_eq!(
            widgets.sidebar.selected_source(),
            SourceFilter::Category(fedora_updater::model::SourceCategory::Apps)
        );
        assert_eq!(
            widgets.ready_queue.filtered_ids(),
            vec![thunderbird.id.clone()]
        );
        assert_eq!(widgets.ready_filter_status.label().as_str(), "1 of 5");
        assert!(widgets.ready_clear_filter.get_visible());
        assert_eq!(
            widgets.ready_list_stack.visible_child_name().as_deref(),
            Some("list")
        );

        widgets.ready_search.set_text("no-such-package");
        assert_eq!(
            widgets.ready_list_stack.visible_child_name().as_deref(),
            Some("empty-filter")
        );
        widgets.ready_empty_clear_btn.emit_clicked();
        assert_eq!(widgets.sidebar.selected_source(), SourceFilter::All);
        assert_eq!(widgets.ready_search.text().as_str(), "");
        assert_eq!(widgets.ready_queue.filtered_count(), 5);
        assert_eq!(
            widgets.ready_list_stack.visible_child_name().as_deref(),
            Some("list")
        );

        // 4) OverlaySplitView Package Inspector: open on activate, toggle off on re-click,
        // show reboot & extension sections cleanly, sync live during Running, close on button.
        assert!(!widgets.inspector_split.shows_sidebar());
        widgets.ready_queue.activate_filtered(0);
        assert!(widgets.inspector_split.shows_sidebar());
        assert_eq!(widgets.inspector.name_text(), "kernel");
        assert_eq!(widgets.inspector.badge_text(), "DNF");
        assert_eq!(widgets.inspector.repo_value().as_deref(), Some("updates"));
        assert_eq!(widgets.inspector.arch_value().as_deref(), Some("x86_64"));
        assert_eq!(
            widgets.inspector.old_version_value().as_deref(),
            Some("6.14.9-300.fc44")
        );
        assert_eq!(widgets.inspector.version_value(), "6.14.11-300.fc44");
        assert_eq!(widgets.inspector.size_value().as_deref(), Some("102 MB"));
        assert!(widgets.inspector.reboot_card_visible());
        assert!(!widgets.inspector.extensions_card_visible());
        assert!(!widgets.inspector.summary_visible());
        assert!(!widgets.inspector.advisories_card_visible());

        // Inspector shows Power Safety Warning card for battery-blocked firmware and hides it otherwise.
        assert!(!widgets.inspector.warning_card_visible());
        let mut warn_fw = uefi.clone();
        warn_fw.preflight_warning = Some(
            "System Firmware requires AC power to install safely. Connect AC power and try again."
                .into(),
        );
        widgets.inspector.paint(&warn_fw);
        assert!(widgets.inspector.warning_card_visible());
        assert!(widgets.inspector.warning_body_text().contains("AC power"));

        // Re-activating active row closes Inspector.
        widgets.ready_queue.activate_filtered(0);
        assert!(!widgets.inspector_split.shows_sidebar());

        // Activate Flatpak Thunderbird (index 3 in All) -> AppStream summary & extension breakdown shown cleanly.
        widgets.ready_queue.activate_filtered(3);
        assert!(widgets.inspector_split.shows_sidebar());
        assert_eq!(widgets.inspector.name_text(), "Thunderbird");
        assert!(widgets.inspector.summary_visible());
        assert_eq!(
            widgets.inspector.summary_text(),
            "Manage emails, news feeds, and calendars"
        );
        assert!(widgets.inspector.extensions_card_visible());
        assert_eq!(
            widgets.inspector.extension_items(),
            vec!["org.freedesktop.Platform.GL.nvidia-570-133-07"]
        );
        assert!(!widgets.inspector.reboot_card_visible());

        // Transitioning into Running keeps Inspector synced on Thunderbird if present, and
        // close button dismisses it cleanly.
        let mut fp_running = thunderbird.clone();
        fp_running.status = PackageStatus::Installing;
        *state.borrow_mut() = AppState {
            phase: Phase::Running(RunningState {
                packages: vec![fp_running.clone(), uefi.clone()],
                active_index: Some(0),
                overall_progress: 0.5,
                phase_label: "Installing".into(),
                current_source: Some(UpdateSource::FlatpakUser),
                current_name: Some("Thunderbird".into()),
                work_progress: Some(0.5),
                pass: fedora_updater::model::RunPass::Apply,
                stage: None,
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            ..Default::default()
        };
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(widgets.inspector_split.shows_sidebar());
        assert_eq!(widgets.run_queue.selected_id().as_deref(), Some(thunderbird.id.as_str()));
        widgets.inspector.close_btn().emit_clicked();
        assert!(!widgets.inspector_split.shows_sidebar());
        assert!(widgets.run_queue.selected_id().is_none());

        // 5) Embedded Activity Log over ConsoleBuffer with \r redraw & ToggleGroup + search filtering.
        super::record_console_output(&console, &widgets, "dnf", "Repositories loaded.", false);
        super::record_console_output(&console, &widgets, "dnf", "[1/2] kernel 25%", true);
        super::record_console_output(&console, &widgets, "dnf", "[1/2] kernel 100%", false);
        super::record_console_output(&console, &widgets, "flatpak-user", "Thunderbird GL.nvidia", false);
        super::record_console_output(&console, &widgets, "fwupd", "UEFI dbx ok", false);

        widgets
            .sidebar
            .views_list()
            .row_at_index(2)
            .expect("Activity Log row")
            .activate();
        assert_eq!(widgets.detail_view.get(), DetailView::ActivityLog);
        assert_eq!(
            widgets.detail_view_stack.visible_child_name().as_deref(),
            Some("activity-log")
        );
        assert_eq!(
            widgets.sidebar.selected_view_name().as_deref(),
            Some("view:log")
        );
        assert_eq!(widgets.window_title.title().as_str(), "Activity Log");
        assert!(widgets.back_to_updates_btn.get_visible());
        assert!(!widgets.console_sheet.reveals_bottom_bar());
        assert!(widgets.activity_log.copy_btn().get_sensitive());
        assert_eq!(widgets.activity_log.active_filter(), LogSourceFilter::All);
        assert!(!widgets.activity_log.current_text().contains("25%"));
        assert!(widgets.activity_log.current_text().contains("100%"));

        // Source ToggleGroup + search filtering.
        widgets
            .activity_log
            .source_toggles()
            .set_active_name(Some("flatpak"));
        assert_eq!(widgets.activity_log.active_filter(), LogSourceFilter::Flatpak);
        assert_eq!(
            widgets.activity_log.current_text(),
            "[flatpak-user] Thunderbird GL.nvidia"
        );
        widgets.activity_log.search_entry().set_text("no-match");
        assert_eq!(
            widgets.activity_log.content_stack().visible_child_name().as_deref(),
            Some("empty")
        );
        assert!(!widgets.activity_log.copy_btn().get_sensitive());

        // Reset Activity Log filter & append live output; background Done render must NOT clobber ActivityLog view.
        widgets.activity_log.search_entry().set_text("");
        widgets
            .activity_log
            .source_toggles()
            .set_active_name(Some("all"));
        super::record_console_output(&console, &widgets, "fwupd", "Done fwupd", false);
        assert!(widgets.activity_log.current_text().contains("Done fwupd"));

        *state.borrow_mut() = AppState {
            phase: Phase::Done {
                packages: vec![uefi],
                duration: "12s".into(),
                needs_reboot: false,
                failed: 0,
                failure_reasons: vec![],
            },
            ..Default::default()
        };
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert_eq!(widgets.detail_view.get(), DetailView::ActivityLog);
        assert_eq!(widgets.window_title.title().as_str(), "Activity Log");

        // Returning to Updates restores active phase title & hides back button.
        widgets.back_to_updates_btn.emit_clicked();
        assert_eq!(widgets.detail_view.get(), DetailView::Updates);
        assert_eq!(
            widgets.detail_view_stack.visible_child_name().as_deref(),
            Some("updates")
        );
        assert!(!widgets.back_to_updates_btn.get_visible());
        assert_eq!(
            widgets.sidebar.selected_view_name().as_deref(),
            Some("view:updates")
        );
        assert_eq!(widgets.window_title.title().as_str(), "All Updates Applied");

        // `win.view-log` action (used by banners, header menu, and Warning/Failed pages) routes cleanly to ActivityLog.
        assert!(WidgetExt::activate_action(&widgets.window, "win.view-log", None).is_ok());
        assert_eq!(widgets.detail_view.get(), DetailView::ActivityLog);
        assert_eq!(
            widgets.detail_view_stack.visible_child_name().as_deref(),
            Some("activity-log")
        );

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_preview_presets_render_cleanly() {
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::DetailView;
        use gtk::prelude::*;
        use libadwaita::prelude::*;

        let presets = [
            "idle",
            "idle-current",
            "idle-warning",
            "auth",
            "checking",
            "ready",
            "ready-native",
            "ready-lumen",
            "ready-warn",
            "running",
            "running-expanded",
            "running-sparkline",
            "done",
            "done-reboot",
            "done-reboot-blocked",
            "done-reboot-auto-blocked",
            "done-reboot-ready",
            "done-partial",
            "failed",
            "log",
            "history",
            "ready-ostree",
            "ready-ostree-mixed",
            "ready-containers",
            "ready-toolchains",
            "running-ostree",
            "done-ostree",
        ];

        for preset in presets {
            let widgets = super::Widgets::for_test();
            super::wire_expander(&widgets);
            let mut console = ConsoleBuffer::new(100);
            console.push_committed_tagged("dnf", "Repositories loaded.");
            console.push_committed_tagged("flatpak-user", "Syncing flathub");
            console.push_committed_tagged("gnome-ext", "Update available: Blur my Shell");
            console.push_committed_tagged("brew", "==> Upgrading ripgrep 14.1.0 -> 14.1.1");
            console.push_committed_tagged("fwupd", "UEFI dbx");

            let cfg = super::super::preview::config_for(preset);
            super::apply_preview_config(&cfg, &widgets);
            super::sync_sidebar_categories(&widgets, &cfg.state);
            super::sync_shell_layout(&widgets);
            super::render(&cfg.state, &console, &widgets);

            match preset {
                "ready" => {
                    assert!(widgets
                        .sidebar
                        .category_row(fedora_updater::model::SourceCategory::Extensions)
                        .get_visible());
                    assert!(widgets
                        .sidebar
                        .category_row(fedora_updater::model::SourceCategory::DevAndContainers)
                        .get_visible());
                }
                "ready-native" => {
                    assert!(widgets.native_dnf_available.get());
                    assert!(widgets.ready_split_update.get_visible());
                    assert!(widgets.ready_selection_bar.get_visible());
                    assert!(!widgets.ready_update.get_visible());
                    assert!(widgets.sidebar.row_security().get_visible());
                    assert!(widgets.sidebar.view_history_row().get_visible());
                }
                "ready-lumen" => {
                    assert!(!widgets.sidebar_open.get());
                    assert!(widgets.split_view.is_collapsed());
                    assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("ready"));
                }
                "running-expanded" => {
                    assert!(widgets.run_completed.is_expanded());
                    assert!(widgets.run_list_scroll.get_visible());
                }
                "running-sparkline" => {
                    assert!(widgets.sidebar.sparkline_card().get_visible());
                    assert!(widgets.sidebar.sparkline().widget().get_visible());
                }
                "done" => {
                    assert!(widgets.done_summary_clamp.get_visible());
                    assert!(!widgets.done_reboot_clamp.get_visible());
                    assert!(widgets
                        .done_summary_detail
                        .label()
                        .contains("Log out and back in"));
                    assert!(widgets.done_btn.has_css_class("suggested-action"));
                }
                "done-reboot" => {
                    assert!(!widgets.done_summary_clamp.get_visible());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert!(widgets.done_reboot_card.has_css_class("reboot-card"));
                    assert!(!widgets.done_reboot_card.has_css_class("reboot-card-ready"));
                    assert_eq!(
                        widgets
                            .done_reboot_leading_stack
                            .visible_child_name()
                            .as_deref(),
                        Some("icon")
                    );
                    assert!(widgets.done_reboot_btn.is_sensitive());
                    assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
                }
                "done-reboot-blocked" => {
                    assert!(!widgets.done_summary_clamp.get_visible());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert!(widgets.done_reboot_card.has_css_class("reboot-card"));
                    assert!(!widgets.done_reboot_card.has_css_class("reboot-card-ready"));
                    assert_eq!(
                        widgets
                            .done_reboot_leading_stack
                            .visible_child_name()
                            .as_deref(),
                        Some("spinner")
                    );
                    assert_eq!(
                        widgets.done_reboot_title.label().as_str(),
                        "Waiting to Restart"
                    );
                    assert!(widgets.done_reboot_detail.label().contains("akmods"));
                    assert!(widgets.done_reboot_btn.get_visible());
                    assert!(!widgets.done_reboot_btn.is_sensitive());
                    assert!(!widgets.done_reboot_btn.has_css_class("suggested-action"));
                    assert!(!widgets.done_reboot_cancel_btn.get_visible());
                }
                "done-reboot-auto-blocked" => {
                    assert!(!widgets.done_summary_clamp.get_visible());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert_eq!(
                        widgets
                            .done_reboot_leading_stack
                            .visible_child_name()
                            .as_deref(),
                        Some("spinner")
                    );
                    assert!(widgets.done_reboot_cancel_btn.get_visible());
                    assert!(!widgets.done_reboot_btn.get_visible());
                    assert!(widgets
                        .done_reboot_detail
                        .label()
                        .contains("restart automatically"));
                }
                "done-reboot-ready" => {
                    assert!(!widgets.done_summary_clamp.get_visible());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert!(!widgets.done_reboot_card.has_css_class("reboot-card"));
                    assert!(widgets.done_reboot_card.has_css_class("reboot-card-ready"));
                    assert_eq!(
                        widgets
                            .done_reboot_leading_stack
                            .visible_child_name()
                            .as_deref(),
                        Some("icon")
                    );
                    assert_eq!(
                        widgets.done_reboot_icon.icon_name().as_deref(),
                        Some("object-select-symbolic")
                    );
                    assert!(widgets.done_reboot_icon.has_css_class("success"));
                    assert_eq!(
                        widgets.done_reboot_title.label().as_str(),
                        "Ready to Restart"
                    );
                    assert!(widgets.done_reboot_btn.is_sensitive());
                    assert!(widgets.done_reboot_btn.has_css_class("suggested-action"));
                }
                "done-partial" => {
                    assert!(widgets.done_problem_banner.is_revealed());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert!(widgets.done_retry_btn.get_visible());
                }
                "log" => {
                    assert_eq!(widgets.detail_view.get(), DetailView::ActivityLog);
                    assert_eq!(
                        widgets.detail_view_stack.visible_child_name().as_deref(),
                        Some("activity-log")
                    );
                }
                "history" => {
                    assert_eq!(widgets.detail_view.get(), DetailView::History);
                    assert_eq!(
                        widgets.detail_view_stack.visible_child_name().as_deref(),
                        Some("history")
                    );
                    assert!(widgets.history_view.counts().1 > 0);
                }
                "ready-ostree" => {
                    assert!(widgets.ostree_booted.get());
                    assert!(!widgets.ready_queue.is_selectable());
                    assert!(!widgets.ready_selection_bar.get_visible());
                    assert!(!widgets.ready_update.get_visible());
                    assert!(widgets.ready_split_update.get_visible());
                    assert_eq!(
                        widgets.ready_split_update.label().as_deref(),
                        Some("Stage System Update")
                    );
                }
                "ready-ostree-mixed" => {
                    assert!(widgets.ostree_booted.get());
                    assert!(widgets.ready_queue.is_selectable());
                    assert!(widgets.ready_selection_bar.get_visible());
                    assert!(widgets.ready_split_update.get_visible());
                }
                "ready-containers" => {
                    assert!(!widgets.ostree_booted.get());
                    assert!(widgets.ready_queue.is_selectable());
                    assert_eq!(widgets.ready_queue.filtered_count(), 2);
                    assert!(widgets.ready_selection_bar.get_visible());
                    assert!(widgets
                        .sidebar
                        .category_row(fedora_updater::model::SourceCategory::DevAndContainers)
                        .get_visible());
                    if let Some(ctr_pkg) = cfg.state.packages().first() {
                        widgets.inspector.paint(ctr_pkg);
                        assert_eq!(widgets.inspector.repo_label_text(), "Base Image");
                        assert_eq!(widgets.inspector.version_label_text(), "Container State");
                        assert!(widgets.inspector.note_card_visible());
                        assert_eq!(widgets.inspector.note_title_text(), "Container Note");
                        assert!(widgets
                            .inspector
                            .note_body_text()
                            .contains("inside the container when run"));
                    }
                }
                "ready-toolchains" => {
                    assert!(!widgets.ostree_booted.get());
                    assert!(widgets.ready_queue.is_selectable());
                    assert_eq!(widgets.ready_queue.filtered_count(), 2);
                    assert!(widgets.ready_selection_bar.get_visible());
                    assert!(widgets
                        .sidebar
                        .category_row(fedora_updater::model::SourceCategory::DevAndContainers)
                        .get_visible());
                    if let Some(tc_pkg) = cfg.state.packages().first() {
                        widgets.inspector.paint(tc_pkg);
                        assert_eq!(widgets.inspector.repo_label_text(), "Repository");
                        assert_eq!(widgets.inspector.version_label_text(), "Available");
                        assert!(!widgets.inspector.note_card_visible());
                    }
                }
                "running-ostree" => {
                    assert!(widgets.ostree_booted.get());
                    assert_eq!(
                        widgets.stack.visible_child_name().as_deref(),
                        Some("running")
                    );
                }
                "done-ostree" => {
                    assert!(widgets.ostree_booted.get());
                    assert!(widgets.done_reboot_clamp.get_visible());
                    assert!(widgets
                        .done_reboot_detail
                        .label()
                        .contains("staged atomic system deployment"));
                }
                _ => {}
            }

            gtk::prelude::GtkWindowExt::destroy(&widgets.window);
        }
    }

    fn verify_phase2_native_controls_and_history() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use fedora_updater::backend::dnf_dbus::{
            HistoryEntry, HistoryPackageChange, HistorySource,
        };
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{
            AdvisoryKind, ApplyMode, DetailView, Package, PackageAdvisory, PackageStatus,
            StageCount, UpdateSource,
        };
        use fedora_updater::orchestrator::WorkerMsg;
        use fedora_updater::presenter::format_size_delta;
        use fedora_updater::state::{AppState, Event, Phase, RunningState};
        use gtk::prelude::*;

        use super::super::history::HistorySourceFilter;
        use super::super::queue_list::QueueList;
        use super::super::sidebar::SourceFilter;

        let widgets = super::Widgets::for_test();
        let state = Rc::new(RefCell::new(AppState::default()));
        let console = Rc::new(RefCell::new(ConsoleBuffer::new(200)));
        widgets.history_loaded.set(true);
        super::wire_observatory_views(&widgets, &state, &console);

        let mut openssl = Package::new_dnf("openssl", "x86_64", "3.2.2-3.fc44", "updates");
        openssl.old_version = Some("3.2.2-1.fc44".into());
        openssl.size_bytes = Some(2_457_600);
        openssl.install_size_delta = Some(400_000);
        openssl.summary = Some("Utilities from the general purpose cryptography library".into());
        openssl.advisories = vec![PackageAdvisory {
            id: "FEDORA-2026-84a1b2c3".into(),
            kind: AdvisoryKind::Security,
            severity: Some("Important".into()),
            cves: vec!["CVE-2026-2401".into()],
            bugzillas: vec!["RHBZ#2458001".into()],
            description: Some("Fixes TLS 1.3 buffer over-read.".into()),
        }];

        let mut kernel = Package::new_dnf("kernel-core", "x86_64", "6.14.12-300.fc44", "updates");
        kernel.old_version = Some("6.14.11-300.fc44".into());
        kernel.size_bytes = Some(18_874_368);

        let mut fp = Package::new_dnf("Thunderbird", "x86_64", "128.3.0", "flathub");
        fp.id = "flatpak:user:app/org.mozilla.Thunderbird/x86_64/stable".into();
        fp.source = UpdateSource::FlatpakUser;
        fp.size_bytes = Some(8_388_608);

        *state.borrow_mut() = AppState {
            phase: Phase::Ready {
                packages: vec![openssl.clone(), kernel.clone(), fp.clone()],
                soft_errors: vec![],
            },
            ..Default::default()
        };

        // 1) CLI fallback invariants (native capabilities disabled).
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(!widgets.ready_selection_bar.get_visible());
        assert!(!widgets.ready_split_update.get_visible());
        assert!(widgets.ready_update.get_visible());
        assert!(!widgets.ready_queue.is_selectable());
        assert!(!widgets.sidebar.view_history_row().get_visible());
        let fallback_row = QueueList::build_row_for_test(
            &openssl,
            super::super::queue_list::QueueRowMode::Review,
            false,
            None,
        );
        assert!(!fallback_row.check_btn().get_visible());

        // 2) Enable native dnf5daemon + fwupd D-Bus capabilities.
        widgets.native_dnf_available.set(true);
        widgets.native_fwupd_available.set(true);
        widgets.sidebar.set_history_available(true);
        super::render(&state.borrow(), &console.borrow(), &widgets);

        assert!(widgets.ready_selection_bar.get_visible());
        assert!(widgets.ready_split_update.get_visible());
        assert!(!widgets.ready_update.get_visible());
        assert!(widgets.ready_queue.is_selectable());
        assert!(widgets.sidebar.view_history_row().get_visible());
        assert!(widgets.sidebar.row_security().get_visible());
        assert_eq!(widgets.sidebar.count_security_text(), "1");

        let sel_row = QueueList::build_selectable_row_for_test(&openssl, true);
        assert!(sel_row.check_btn().get_visible());
        assert!(sel_row.check_btn().is_active());
        assert!(sel_row.sec_tag().get_visible());
        assert_eq!(sel_row.sec_tag().label().as_str(), "CVE-2026-2401");

        // 3) Selective checkboxes, indeterminate Toggle All Selected, empty selection gating, and SplitButton modes.
        assert!(widgets.ready_queue.set_selected_by_id(&kernel.id, false));
        assert!(widgets.ready_select_all.is_inconsistent());
        assert_eq!(widgets.ready_queue.selected_ids().len(), 2);
        assert!(widgets
            .ready_selection_summary
            .text()
            .as_str()
            .contains("2 of 3 selected"));
        assert!(widgets
            .ready_split_update
            .label()
            .as_deref()
            .unwrap_or("")
            .starts_with("Update 2 of 3"));

        widgets.ready_queue.set_all_selected(false);
        assert!(!widgets.ready_split_update.get_sensitive());
        widgets.ready_queue.set_all_selected(true);
        assert!(widgets.ready_split_update.get_sensitive());
        assert!(!widgets.ready_select_all.is_inconsistent());
        assert!(widgets.ready_select_all.is_active());

        let menu_model = widgets
            .ready_split_update
            .menu_model()
            .expect("ready_split_update menu-model should be set");
        let section = menu_model
            .item_link(0, gtk::gio::MENU_LINK_SECTION)
            .expect("ready_split_update menu-model should contain a section");
        let expected_items = [
            ("Update All", "live"),
            ("Update & Restart", "live-reboot"),
            ("Prepare Offline Update", "offline"),
            ("Download Only", "download-only"),
        ];
        assert_eq!(section.n_items(), expected_items.len() as i32);
        for (idx, (expected_label, expected_target)) in expected_items.iter().enumerate() {
            let idx = idx as i32;
            let label = section
                .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_LABEL, None)
                .and_then(|v| v.str().map(str::to_string));
            let action = section
                .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_ACTION, None)
                .and_then(|v| v.str().map(str::to_string));
            let target = section
                .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_TARGET, None)
                .and_then(|v| v.str().map(str::to_string));
            assert_eq!(label.as_deref(), Some(*expected_label));
            assert_eq!(action.as_deref(), Some("win.apply-mode"));
            assert_eq!(target.as_deref(), Some(*expected_target));
        }

        let apply_mode_action = gtk::gio::prelude::ActionMapExt::lookup_action(&widgets.window, "apply-mode")
            .expect("win.apply-mode action should be registered");
        assert!(apply_mode_action.is_enabled());
        assert_eq!(
            apply_mode_action
                .state()
                .and_then(|v| v.str().map(str::to_string))
                .as_deref(),
            Some("live")
        );

        for (mode_str, expected_mode, expected_prefix) in [
            ("offline", ApplyMode::OfflineOnReboot, "Prepare Offline Update"),
            ("download-only", ApplyMode::DownloadOnly, "Download Only"),
            ("live-reboot", ApplyMode::LiveAndReboot, "Update & Restart"),
            ("live", ApplyMode::Live, "Update All"),
        ] {
            assert!(WidgetExt::activate_action(
                &widgets.window,
                "win.apply-mode",
                Some(&mode_str.to_variant()),
            )
            .is_ok());
            assert_eq!(widgets.apply_mode.get(), expected_mode);
            assert_eq!(
                apply_mode_action
                    .state()
                    .and_then(|v| v.str().map(str::to_string))
                    .as_deref(),
                Some(mode_str)
            );
            let label = widgets
                .ready_split_update
                .label()
                .map(|g| g.to_string())
                .unwrap_or_default();
            assert!(
                label.starts_with(expected_prefix),
                "mode {mode_str}: expected prefix {expected_prefix}, got {label}"
            );
        }

        // 4) Sidebar Security Fixes filter + Inspector CVE / RHBZ / disk-delta cards.
        widgets.sidebar.row_security().activate();
        assert_eq!(widgets.sidebar.selected_source(), SourceFilter::Security);
        assert_eq!(widgets.ready_queue.filtered_count(), 1);
        widgets.ready_queue.activate_filtered(0);
        assert!(widgets.inspector_split.shows_sidebar());
        assert!(widgets.inspector.advisories_card_visible());
        let adv_text = widgets.inspector.advisory_summary_text();
        assert!(adv_text.contains("CVE-2026-2401"), "{adv_text}");
        assert!(adv_text.contains("RHBZ#2458001"), "{adv_text}");
        assert!(adv_text.contains("Important"), "{adv_text}");
        assert_eq!(
            widgets.inspector.disk_delta_value(),
            Some(format_size_delta(400_000))
        );

        // 5) ThroughputSparkline + ApplyMode::LiveAndReboot auto-reboot via handle_worker_with_reboot.
        *state.borrow_mut() = AppState {
            phase: Phase::Running(RunningState {
                packages: vec![Package {
                    status: PackageStatus::Downloading,
                    ..openssl.clone()
                }],
                active_index: Some(0),
                overall_progress: 0.25,
                phase_label: "Downloading packages".into(),
                current_source: Some(UpdateSource::Dnf),
                current_name: Some("openssl".into()),
                work_progress: Some(0.25),
                pass: fedora_updater::model::RunPass::Download,
                stage: Some(StageCount {
                    current: 1,
                    total: 4,
                }),
                needs_reboot: false,
                failed_sources: vec![],
                failure_reasons: vec![],
            }),
            apply_mode: ApplyMode::LiveAndReboot,
            ..Default::default()
        };
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(!widgets.sidebar.sparkline_card().get_visible());

        super::handle_worker_with_reboot(
            &state,
            &console,
            &widgets,
            WorkerMsg::Throughput {
                bytes_per_sec: 12_500_000.0,
                downloaded_bytes: 12_500_000,
                total_bytes: 50_000_000,
            },
            || {},
            || {},
            || {},
            || {},
        );
        assert!(widgets.sidebar.sparkline_card().get_visible());
        assert!(widgets.sidebar.sparkline().widget().get_visible());

        let auto_reboot_fired = Rc::new(Cell::new(false));
        let flag = auto_reboot_fired.clone();
        super::handle_worker_with_reboot(
            &state,
            &console,
            &widgets,
            WorkerMsg::Event(Event::ApplyComplete {
                needs_reboot: false,
            }),
            || {},
            || {},
            || {},
            move || flag.set(true),
        );
        assert!(auto_reboot_fired.get());

        // LiveAndReboot must NOT auto-reboot when failure_reasons is non-empty, even if failed == 0;
        // instead it runs reboot preflight so the user sees the banner and safe-restart card.
        let mut glibc_completed = Package::new_dnf("glibc", "x86_64", "2.43-10.fc44", "updates");
        glibc_completed.status = PackageStatus::Completed;
        *state.borrow_mut() = AppState {
            phase: Phase::Running(fedora_updater::state::RunningState {
                packages: vec![glibc_completed],
                active_index: None,
                overall_progress: 1.0,
                phase_label: "Installing packages".into(),
                current_source: Some(UpdateSource::Dnf),
                current_name: None,
                work_progress: None,
                pass: fedora_updater::model::RunPass::Apply,
                stage: None,
                needs_reboot: true,
                failed_sources: vec![UpdateSource::Dnf],
                failure_reasons: vec![
                    "System: Scriptlet error (triggerin, exit 1) for systemd".into()
                ],
            }),
            apply_mode: ApplyMode::LiveAndReboot,
            ..Default::default()
        };
        let blocked_auto_reboot = Rc::new(Cell::new(false));
        let preflight_ran = Rc::new(Cell::new(false));
        let auto_flag = blocked_auto_reboot.clone();
        let pre_flag = preflight_ran.clone();
        super::handle_worker_with_reboot(
            &state,
            &console,
            &widgets,
            WorkerMsg::Event(Event::ApplyComplete {
                needs_reboot: true,
            }),
            || {},
            || {},
            move || pre_flag.set(true),
            move || auto_flag.set(true),
        );
        assert!(!blocked_auto_reboot.get());
        assert!(preflight_ran.get());

        // 6) Update History page (`DetailView::History`), source toggles & search filtering.
        widgets.history_view.set_entries(vec![
            HistoryEntry {
                id: "dnf-txn-203".into(),
                source: HistorySource::Dnf,
                timestamp: 1_795_224_552,
                title: "openssl + 1 more".into(),
                description: "dnf update -y".into(),
                status: "Ok".into(),
                succeeded: true,
                changes: vec![HistoryPackageChange {
                    name: "openssl".into(),
                    arch: "x86_64".into(),
                    evr: "3.2.2-3.fc44".into(),
                    original_evr: Some("3.2.2-1.fc44".into()),
                    action: "Upgraded".into(),
                }],
            },
            HistoryEntry {
                id: "fwupd-uefi-2026".into(),
                source: HistorySource::Firmware,
                timestamp: 1_795_150_000,
                title: "System Firmware".into(),
                description: "uefi_capsule".into(),
                status: "Restart Required".into(),
                succeeded: true,
                changes: vec![],
            },
        ]);

        assert!(WidgetExt::activate_action(&widgets.window, "win.view-history", None).is_ok());
        assert_eq!(widgets.detail_view.get(), DetailView::History);
        assert_eq!(
            widgets.detail_view_stack.visible_child_name().as_deref(),
            Some("history")
        );
        assert_eq!(
            widgets.history_view.visible_child_name().as_deref(),
            Some("list")
        );
        assert_eq!(widgets.history_view.counts(), (2, 2));
        assert!(widgets.history_view.refresh_btn().get_sensitive());

        widgets.history_view.select_source_for_test("dnf");
        assert_eq!(widgets.history_view.active_filter(), HistorySourceFilter::System);
        assert_eq!(widgets.history_view.counts(), (1, 2));
        widgets.history_view.select_source_for_test("fwupd");
        assert_eq!(widgets.history_view.active_filter(), HistorySourceFilter::Firmware);
        assert_eq!(widgets.history_view.counts(), (1, 2));
        widgets.history_view.select_source_for_test("all");
        assert_eq!(widgets.history_view.active_filter(), HistorySourceFilter::All);
        assert_eq!(widgets.history_view.counts(), (2, 2));

        widgets.history_view.set_search_for_test("no-such-package");
        assert_eq!(widgets.history_view.counts(), (0, 2));
        assert_eq!(
            widgets.history_view.visible_child_name().as_deref(),
            Some("empty")
        );
        widgets.history_view.set_search_for_test("openssl");
        assert_eq!(widgets.history_view.counts(), (1, 2));
        assert_eq!(
            widgets.history_view.visible_child_name().as_deref(),
            Some("list")
        );

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_preferences_dialog_and_dynamic_sidebar() {
        use std::cell::RefCell;
        use std::collections::BTreeMap;
        use std::rc::Rc;

        use fedora_updater::model::SourceCategory;
        use fedora_updater::orchestrator::SourceAvailability;
        use fedora_updater::state::{AppState, Phase};
        use gtk::prelude::*;
        use libadwaita::prelude::*;

        let widgets = super::Widgets::for_test();
        let state = Rc::new(RefCell::new(AppState::default()));
        let console = Rc::new(RefCell::new(fedora_updater::console::ConsoleBuffer::new(100)));
        super::wire_observatory_views(&widgets, &state, &console);

        // 1) Default host sidebar shows System, Apps, Firmware and hides unused categories.
        super::sync_sidebar_categories(&widgets, &state.borrow());
        assert_eq!(
            widgets.sidebar.visible_categories(),
            vec![
                SourceCategory::System,
                SourceCategory::Apps,
                SourceCategory::Firmware,
            ]
        );
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::Extensions)
            .get_visible());
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::DevAndContainers)
            .get_visible());

        // 2) win.preferences action is registered on the window.
        assert!(WidgetExt::activate_action(&widgets.window, "win.preferences", None).is_ok());

        // 3) PreferencesDialog renders availability subtitles, persists toggles, and dynamically hides categories.
        let mut availability = BTreeMap::new();
        availability.insert(
            "dnf".into(),
            SourceAvailability {
                pref_key: "dnf",
                installed: true,
                subtitle: "Installed (dnf5daemon D-Bus)".into(),
            },
        );
        availability.insert(
            "flatpak".into(),
            SourceAvailability {
                pref_key: "flatpak",
                installed: true,
                subtitle: "Installed".into(),
            },
        );
        availability.insert(
            "gnome-extensions".into(),
            SourceAvailability {
                pref_key: "gnome-extensions",
                installed: false,
                subtitle: "GNOME Shell session D-Bus unavailable".into(),
            },
        );
        availability.insert(
            "homebrew".into(),
            SourceAvailability {
                pref_key: "homebrew",
                installed: false,
                subtitle: "Not installed".into(),
            },
        );
        for key in ["rustup", "mise"] {
            availability.insert(
                key.into(),
                SourceAvailability {
                    pref_key: key,
                    installed: false,
                    subtitle: "Not installed".into(),
                },
            );
        }
        availability.insert(
            "distrobox".into(),
            SourceAvailability {
                pref_key: "distrobox",
                installed: false,
                subtitle: "Not installed".into(),
            },
        );
        availability.insert(
            "toolbx".into(),
            SourceAvailability {
                pref_key: "toolbx",
                installed: true,
                subtitle: "Updates installed containers when enabled".into(),
            },
        );
        availability.insert(
            "firmware".into(),
            SourceAvailability {
                pref_key: "firmware",
                installed: false,
                subtitle: "Not installed".into(),
            },
        );
        *widgets.source_availability.borrow_mut() = availability.clone();

        let dir = tempfile::tempdir().expect("tempdir");
        let prefs_path = dir.path().join("ui.json");
        let current_prefs = widgets.prefs.borrow().clone();
        let handle = {
            let widgets_cb = widgets.clone();
            let state_cb = state.clone();
            let prefs_path = prefs_path.clone();
            super::preferences::build_preferences_dialog(
                &current_prefs,
                &availability,
                move |key, enabled| {
                    super::apply_source_preference_change(&widgets_cb, &state_cb, key, enabled);
                    super::prefs::save_to(&prefs_path, &widgets_cb.prefs.borrow())
                        .expect("save prefs to temp ui.json");
                },
                |_| {},
            )
        };

        assert_eq!(handle.switches.len(), 9);
        assert_eq!(
            handle.switches["dnf"].subtitle().as_deref(),
            Some("Installed (dnf5daemon D-Bus)")
        );
        assert_eq!(
            handle.switches["gnome-extensions"].subtitle().as_deref(),
            Some("GNOME Shell session D-Bus unavailable")
        );
        assert_eq!(
            handle.switches["homebrew"].subtitle().as_deref(),
            Some("Not installed")
        );
        for key in ["rustup", "mise"] {
            assert_eq!(
                handle.switches[key].subtitle().as_deref(),
                Some("Not installed")
            );
            assert!(handle.switches[key].is_active());
        }
        assert_eq!(
            handle.switches["distrobox"].subtitle().as_deref(),
            Some("Not installed")
        );
        assert_eq!(
            handle.switches["toolbx"].subtitle().as_deref(),
            Some("Updates installed containers when enabled")
        );
        assert!(!handle.switches["distrobox"].is_active());
        assert!(!handle.switches["toolbx"].is_active());
        assert_eq!(
            handle.switches["firmware"].subtitle().as_deref(),
            Some("Not installed")
        );
        assert!(!handle.all_disabled_group.get_visible());
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::Extensions)
            .get_visible());
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::DevAndContainers)
            .get_visible());

        // Enabling opt-in Toolbx persists into enabled_opt_in_sources and reveals Dev & Containers.
        handle.switches["toolbx"].set_active(true);
        assert!(widgets.prefs.borrow().is_source_enabled("toolbx"));
        assert!(super::prefs::load_from(&prefs_path)
            .enabled_opt_in_sources
            .contains("toolbx"));
        assert!(widgets
            .sidebar
            .category_row(SourceCategory::DevAndContainers)
            .get_visible());
        handle.switches["toolbx"].set_active(false);
        assert!(!widgets.prefs.borrow().is_source_enabled("toolbx"));
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::DevAndContainers)
            .get_visible());

        // Toggling Flatpak off updates UiPrefs, persists to temp ui.json, and hides Apps row.
        handle.switches["flatpak"].set_active(false);
        assert!(!widgets.prefs.borrow().is_source_enabled("flatpak"));
        let disk_prefs = super::prefs::load_from(&prefs_path);
        assert!(!disk_prefs.is_source_enabled("flatpak"));
        assert!(!widgets
            .sidebar
            .category_row(SourceCategory::Apps)
            .get_visible());
        assert_eq!(
            widgets.sidebar.visible_categories(),
            vec![SourceCategory::System]
        );

        // Disabling remaining sources reveals inline warning hint; re-enabling one clears it.
        handle.switches["dnf"].set_active(false);
        handle.switches["gnome-extensions"].set_active(false);
        handle.switches["homebrew"].set_active(false);
        handle.switches["rustup"].set_active(false);
        handle.switches["mise"].set_active(false);
        handle.switches["firmware"].set_active(false);
        assert!(widgets.prefs.borrow().source_config().all_disabled());
        assert!(handle.all_disabled_group.get_visible());

        handle.switches["dnf"].set_active(true);
        assert!(!widgets.prefs.borrow().source_config().all_disabled());
        assert!(!handle.all_disabled_group.get_visible());
        assert_eq!(
            widgets.sidebar.visible_categories(),
            vec![SourceCategory::System]
        );

        // Detecting Homebrew + GNOME Shell Extensions reveals both categories and enables selective apply without dnf5daemon.
        handle.switches["gnome-extensions"].set_active(true);
        handle.switches["homebrew"].set_active(true);
        widgets.source_availability.borrow_mut().insert(
            "gnome-extensions".into(),
            SourceAvailability {
                pref_key: "gnome-extensions",
                installed: true,
                subtitle: "Available (GNOME Shell session D-Bus)".into(),
            },
        );
        widgets.source_availability.borrow_mut().insert(
            "homebrew".into(),
            SourceAvailability {
                pref_key: "homebrew",
                installed: true,
                subtitle: "Installed (/home/linuxbrew/.linuxbrew/bin/brew)".into(),
            },
        );
        super::sync_sidebar_categories(&widgets, &state.borrow());
        assert!(widgets
            .sidebar
            .category_row(SourceCategory::Extensions)
            .get_visible());
        assert!(widgets
            .sidebar
            .category_row(SourceCategory::DevAndContainers)
            .get_visible());

        let ext_pkg = fedora_updater::model::Package::new_gnome_extension(
            "blur-my-shell@aunetx",
            "Blur my Shell",
            Some("v47".into()),
            None,
            None,
        );
        let brew_pkg = fedora_updater::model::Package::new_homebrew(
            "ripgrep",
            Some("14.1.0".into()),
            "14.1.1",
            "homebrew/core",
            false,
        );
        let dbox_pkg = fedora_updater::model::Package::new_container(
            fedora_updater::model::UpdateSource::Distrobox,
            "a1b2c3d4e5f6",
            "fedora-dev",
            "Up 2 hours",
            "registry.fedoraproject.org/fedora-toolbox:43",
            None,
        );
        assert!(super::can_selective_apply(
            &[ext_pkg.clone(), brew_pkg.clone(), dbox_pkg.clone()],
            false,
            false
        ));
        *state.borrow_mut() = AppState {
            phase: Phase::Ready {
                packages: vec![ext_pkg, brew_pkg, dbox_pkg],
                soft_errors: vec![],
            },
            ..Default::default()
        };
        widgets.native_dnf_available.set(false);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert!(widgets.ready_queue.is_selectable());
        assert!(widgets.ready_selection_bar.get_visible());
        assert!(widgets.ready_split_update.get_visible());

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_ostree_ui_adaptation() {
        use super::super::queue_list::QueueList;
        use fedora_updater::model::{Package, UpdateSource};
        use fedora_updater::orchestrator::default_source_availability_for_host;
        use fedora_updater::state::{AppState, Phase};
        use gtk::prelude::*;

        fn split_menu_items(split: &libadwaita::SplitButton) -> Vec<(String, String)> {
            let menu_model = split
                .menu_model()
                .expect("ready_split_update menu-model should be set");
            let section = menu_model
                .item_link(0, gtk::gio::MENU_LINK_SECTION)
                .expect("ready_split_update menu-model should contain a section");
            (0..section.n_items())
                .map(|idx| {
                    let label = section
                        .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_LABEL, None)
                        .and_then(|v| v.str().map(str::to_string))
                        .unwrap_or_default();
                    let target = section
                        .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_TARGET, None)
                        .and_then(|v| v.str().map(str::to_string))
                        .unwrap_or_default();
                    (label, target)
                })
                .collect()
        }

        // 1) Host-mode sidebar + ActivityLog system toggle labeling.
        let widgets = super::Widgets::for_test();
        assert_eq!(
            widgets.activity_log.system_toggle_label().as_deref(),
            Some("DNF")
        );
        widgets.ostree_booted.set(true);
        super::sync_sidebar_categories(&widgets, &AppState::default());
        assert_eq!(
            widgets.activity_log.system_toggle_label().as_deref(),
            Some("OSTree")
        );
        widgets.ostree_booted.set(false);
        super::sync_sidebar_categories(&widgets, &AppState::default());
        assert_eq!(
            widgets.activity_log.system_toggle_label().as_deref(),
            Some("DNF")
        );

        // 2) Preferences render rpm-ostree (never DNF) on Atomic hosts and gate all-disabled banner.
        let ostree_avail = default_source_availability_for_host(true);
        let prefs = super::prefs::UiPrefs::default();
        let pref_handle =
            super::preferences::build_preferences_dialog(&prefs, &ostree_avail, |_, _| {}, |_| {});
        assert_eq!(pref_handle.switches.len(), 9);
        assert!(pref_handle.switches.contains_key("rpm-ostree"));
        assert!(!pref_handle.switches.contains_key("dnf"));
        assert!(!pref_handle.switches["distrobox"].is_active());
        assert!(!pref_handle.switches["toolbx"].is_active());
        assert!(!pref_handle.all_disabled_group.get_visible());
        for key in [
            "rpm-ostree",
            "flatpak",
            "gnome-extensions",
            "homebrew",
            "rustup",
            "mise",
            "firmware",
        ] {
            pref_handle.switches[key].set_active(false);
        }
        assert!(pref_handle.all_disabled_group.get_visible());

        // 3) Individual OSTree row checkbox stays active, insensitive, and carries atomic tooltip.
        let ostree_pkg = Package::new_rpm_ostree(
            "upgraded",
            "kernel",
            "x86_64",
            Some("6.14.10-300.fc44".into()),
            "6.14.11-300.fc44",
            "fedora:fedora/44/x86_64/silverblue",
            "Upgraded",
            Some("Target deployment: 44.20261124.0".into()),
        );
        let locked_row = QueueList::build_selectable_row_for_test(&ostree_pkg, false);
        assert!(locked_row.check_btn().get_visible());
        assert!(locked_row.check_btn().is_active());
        assert!(!locked_row.check_btn().is_sensitive());
        assert_eq!(
            locked_row.check_btn().tooltip_text().as_deref(),
            Some("Atomic system updates apply together")
        );

        // 4) Pure OSTree Ready menu vs mixed OSTree + selective menu & selection locking.
        let ostree_only_cfg = super::super::preview::config_for("ready-ostree");
        super::apply_preview_config(&ostree_only_cfg, &widgets);
        super::sync_sidebar_categories(&widgets, &ostree_only_cfg.state);
        super::render(
            &ostree_only_cfg.state,
            &fedora_updater::console::ConsoleBuffer::new(16),
            &widgets,
        );
        assert!(!widgets.ready_queue.is_selectable());
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Stage System Update".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
            ]
        );

        let mixed_cfg = super::super::preview::config_for("ready-ostree-mixed");
        super::apply_preview_config(&mixed_cfg, &widgets);
        super::sync_sidebar_categories(&widgets, &mixed_cfg.state);
        super::render(
            &mixed_cfg.state,
            &fedora_updater::console::ConsoleBuffer::new(16),
            &widgets,
        );
        assert!(widgets.ready_queue.is_selectable());
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Update All".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
                ("Download Only".into(), "download-only".into()),
            ]
        );
        widgets.ready_queue.set_all_selected(false);
        assert_eq!(widgets.ready_queue.selected_ids().len(), 2);
        let ostree_id = match &mixed_cfg.state.phase {
            Phase::Ready { packages, .. } => packages
                .iter()
                .find(|p| p.source == UpdateSource::RpmOstree)
                .unwrap()
                .id
                .clone(),
            _ => unreachable!(),
        };
        let flatpak_id = match &mixed_cfg.state.phase {
            Phase::Ready { packages, .. } => packages
                .iter()
                .find(|p| p.source == UpdateSource::FlatpakUser)
                .unwrap()
                .id
                .clone(),
            _ => unreachable!(),
        };
        assert!(!widgets.ready_queue.set_selected_by_id(&ostree_id, false));
        assert_eq!(widgets.ready_queue.selected_ids().len(), 2);
        widgets.ready_queue.set_all_selected(true);
        assert_eq!(widgets.ready_queue.selected_ids().len(), 4);
        assert!(widgets.ready_queue.set_selected_by_id(&flatpak_id, false));
        assert_eq!(widgets.ready_queue.selected_ids().len(), 3);

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    /// Serialized on a single thread because GTK4/Libadwaita asserts main-thread ownership.
    #[test]
    fn gtk_widget_window_rows_and_dialogs_e2e() {
        if let Err(err) = libadwaita::init() {
            if std::env::var_os("FEDORA_UPDATER_REQUIRE_GTK").is_some()
                || std::env::var_os("GDK_BACKEND").is_some()
            {
                panic!("GTK/libadwaita initialization failed under required/explicit backend: {err}");
            }
            eprintln!(
                "note: skipping GTK widget E2E without an active display ({err}); run ./scripts/test-ui-headless.sh"
            );
            return;
        }

        verify_rows_widgets();
        verify_dialogs_widgets();
        verify_all_phases_narrow_and_recovery();
        verify_console_drawer_and_deltas();
        verify_handle_worker_full_replay();
        verify_observatory_shell_theme_and_charts();
        verify_queue_inspector_and_activity_log();
        verify_preview_presets_render_cleanly();
        verify_phase2_native_controls_and_history();
        verify_preferences_dialog_and_dynamic_sidebar();
        verify_ostree_ui_adaptation();
        verify_cleanup_and_custom_hooks_ui();
        verify_fail_closed_dispatch_and_operation_guards();
        verify_apply_mode_menu_gating_for_cli_dnf();
    }

    fn collect_widget_labels(root: &gtk::Widget, out: &mut Vec<String>) {
        use gtk::prelude::*;

        if let Ok(lbl) = root.clone().downcast::<gtk::Label>() {
            let txt = lbl.text().to_string();
            if !txt.is_empty() {
                out.push(txt);
            }
        }
        let mut child = root.first_child();
        while let Some(c) = child {
            collect_widget_labels(&c, out);
            child = c.next_sibling();
        }
    }

    fn verify_cleanup_and_custom_hooks_ui() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use fedora_updater::backend::cleanup::{CleanupItem, CleanupPlan, CleanupSource};
        use fedora_updater::backend::hooks::CustomHook;
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::orchestrator::default_source_availability;
        use gtk::prelude::*;
        use libadwaita::prelude::*;

        // 1) Cleanup banner shows on Idle::Current and Done when reclaimable items exist.
        let widgets = super::Widgets::for_test();
        let idle_cfg = super::super::preview::config_for("idle-cleanup");
        super::apply_preview_config(&idle_cfg, &widgets);
        super::render(&idle_cfg.state, &ConsoleBuffer::new(16), &widgets);
        assert!(widgets.idle_cleanup_slot.get_visible());
        assert!(widgets.idle_cleanup.root().get_visible());
        assert!(!widgets.done_cleanup_slot.get_visible());
        assert!(widgets
            .idle_cleanup
            .title
            .text()
            .as_str()
            .contains("Clean up 3 unused items"));

        let done_cfg = super::super::preview::config_for("done-cleanup");
        super::apply_preview_config(&done_cfg, &widgets);
        super::render(&done_cfg.state, &ConsoleBuffer::new(16), &widgets);
        assert!(!widgets.idle_cleanup_slot.get_visible());
        assert!(widgets.done_cleanup_slot.get_visible());
        assert!(widgets.done_cleanup.root().get_visible());

        // 2) Confirmation dialog lists exact items and sizes without auto-deleting.
        let plan = idle_cfg.sample_cleanup.clone().expect("sample cleanup plan");
        let confirmed = Arc::new(AtomicBool::new(false));
        let confirmed_cb = confirmed.clone();
        let dlg = super::super::dialogs::build_cleanup_confirm_dialog(&plan, move || {
            confirmed_cb.store(true, Ordering::SeqCst);
        });
        assert!(!confirmed.load(Ordering::SeqCst));
        assert_eq!(dlg.heading().as_deref(), Some("Clean up 3 unused items?"));
        let extra = dlg.extra_child().expect("cleanup item list");
        let mut labels = Vec::new();
        collect_widget_labels(&extra, &mut labels);
        let joined = labels.join(" | ");
        assert!(joined.contains("GNOME Application Platform (45)"));
        assert!(joined.contains("gdbm"));

        // 3) Custom Hooks preferences escape Pango characters (&, <), toggle, edit, and delete cleanly.
        assert!(super::super::prefs::UiPrefs::default().custom_hooks.is_empty());
        let prefs = super::super::prefs::UiPrefs {
            custom_hooks: vec![CustomHook {
                name: "Rust & Tools <dev>".into(),
                check_command: Some("cargo install-update --list && echo ok".into()),
                apply_command: "cargo install-update -a".into(),
                enabled: true,
            }],
            ..Default::default()
        };
        let avail = default_source_availability();
        let observed: Rc<RefCell<Vec<CustomHook>>> = Rc::new(RefCell::new(prefs.custom_hooks.clone()));
        let observed_cb = observed.clone();
        let pref_handle = super::super::preferences::build_preferences_dialog(
            &prefs,
            &avail,
            |_, _| {},
            move |hooks| {
                *observed_cb.borrow_mut() = hooks.to_vec();
            },
        );
        assert_eq!(pref_handle.switches.len(), 9);
        assert_eq!(pref_handle.custom_hooks_group.title().as_str(), "Custom Hooks");
        let mut add_btn_labels = Vec::new();
        collect_widget_labels(pref_handle.add_hook_button.upcast_ref(), &mut add_btn_labels);
        assert!(add_btn_labels.iter().any(|l| l == "Add Hook"));
        assert_eq!(pref_handle.hook_switches.borrow().len(), 1);
        assert!(pref_handle.hook_switches.borrow()[0].is_active());
        pref_handle.hook_switches.borrow()[0].set_active(false);
        assert!(!observed.borrow()[0].enabled);

        // Editor modal validates, offers static presets, & emits normalized hook.
        let saved: Rc<RefCell<Option<CustomHook>>> = Rc::new(RefCell::new(None));
        let saved_cb = saved.clone();
        let editor = super::super::preferences::build_hook_editor_dialog(None, move |hook| {
            *saved_cb.borrow_mut() = Some(hook);
        });
        assert!(!editor.save_btn.is_sensitive());
        let combo = editor
            .template_row
            .as_ref()
            .expect("new hook editor should expose Template ComboRow");
        assert_eq!(combo.selected(), 0);
        assert_eq!(editor.name_entry.text().as_str(), "");
        assert_eq!(editor.check_entry.text().as_str(), "");
        assert_eq!(editor.apply_entry.text().as_str(), "");

        editor.dialog.present(Some(&widgets.window));
        combo.set_selected(1);
        assert_eq!(editor.name_entry.text().as_str(), "uv tools");
        assert_eq!(editor.check_entry.text().as_str(), "");
        assert_eq!(
            editor.apply_entry.text().as_str(),
            "uv tool upgrade --all"
        );
        assert!(editor.save_btn.is_sensitive());

        combo.set_selected(2);
        assert_eq!(editor.name_entry.text().as_str(), "pipx apps");
        assert_eq!(editor.apply_entry.text().as_str(), "pipx upgrade-all");

        combo.set_selected(0);
        assert_eq!(editor.name_entry.text().as_str(), "");
        assert_eq!(editor.check_entry.text().as_str(), "");
        assert_eq!(editor.apply_entry.text().as_str(), "");
        assert!(!editor.save_btn.is_sensitive());

        combo.set_selected(1);
        editor.save_btn.emit_clicked();
        let templated = saved.borrow().clone().expect("saved template hook");
        assert_eq!(templated.name, "uv tools");
        assert_eq!(templated.check_command, None);
        assert_eq!(templated.apply_command, "uv tool upgrade --all");
        assert!(templated.enabled);

        let edit_existing = super::super::preferences::build_hook_editor_dialog(Some(&templated), |_| {});
        assert!(edit_existing.template_row.is_none());

        let saved2: Rc<RefCell<Option<CustomHook>>> = Rc::new(RefCell::new(None));
        let saved2_cb = saved2.clone();
        let editor2 = super::super::preferences::build_hook_editor_dialog(None, move |hook| {
            *saved2_cb.borrow_mut() = Some(hook);
        });
        editor2.dialog.present(Some(&widgets.window));
        editor2.name_entry.set_text("Chezmoi & Dotfiles");
        editor2.check_entry.set_text("");
        editor2.apply_entry.set_text("chezmoi update");
        assert!(editor2.save_btn.is_sensitive());
        editor2.save_btn.emit_clicked();
        let added = saved2.borrow().clone().expect("saved hook");
        assert_eq!(added.name, "Chezmoi & Dotfiles");
        assert_eq!(added.check_command, None);
        assert_eq!(added.apply_command, "chezmoi update");

        // Delete button removes row and notifies listener.
        let del_btn = pref_handle.hook_delete_buttons.borrow()[0].clone();
        del_btn.emit_clicked();
        assert!(observed.borrow().is_empty());
        assert!(pref_handle.hook_switches.borrow().is_empty());

        let single_plan = CleanupPlan {
            items: vec![CleanupItem {
                source: CleanupSource::Homebrew,
                id: "xz".into(),
                name: "xz".into(),
                size_bytes: None,
                user_scope: true,
            }],
            warnings: Vec::new(),
        };
        assert_eq!(single_plan.summary_banner_title(), "Clean up 1 unused item");

        // 4) Run Log Preferences: file transparency, toggle, smart retention trim prompt,
        //    Cancel / Keep for Now / inline Trim Now / Clear confirmation.
        {
            use fedora_updater::run_log::{
                self, RunKind, RunLogEntry, SourceRunStatus, SourceRunSummary,
                RUN_LOG_SCHEMA_VERSION,
            };
            use super::super::preferences::{build_preferences_dialog_with_log, RunLogPrefsUpdate};

            let tmp = tempfile::tempdir().expect("tempdir for run log UI test");
            let log_path = tmp.path().join("runs.jsonl");
            let now = 1_800_000_000i64;
            let day = 86_400i64;
            let make_entry = |ts: i64| RunLogEntry {
                v: RUN_LOG_SCHEMA_VERSION,
                ts,
                app_version: "0.6.1".into(),
                kind: RunKind::Check,
                duration_ms: 1200,
                apply_mode: None,
                sources: vec![SourceRunSummary {
                    source: "dnf".into(),
                    backend: "dnf5daemon".into(),
                    status: SourceRunStatus::Ok,
                    duration_ms: 900,
                    items: 5,
                    security: 1,
                    bytes: 1_000_000,
                    retried: false,
                    fallback: false,
                    dnf: None,
                    note: None,
                }],
                needs_reboot: false,
            };
            // 305-day-old entry (275 extra days beyond a 30-day limit) + 5-day-old entry.
            run_log::append_and_maintain(&log_path, &make_entry(now - 305 * day), 365, None, now - 305 * day)
                .unwrap();
            run_log::append_and_maintain(&log_path, &make_entry(now - 5 * day), 365, None, now - 5 * day)
                .unwrap();

            let log_prefs = super::super::prefs::UiPrefs {
                log_retention_days: 365,
                ..Default::default()
            };
            let updates: Rc<RefCell<Vec<RunLogPrefsUpdate>>> = Rc::new(RefCell::new(Vec::new()));
            let updates_cb = updates.clone();
            let handle = build_preferences_dialog_with_log(
                &log_prefs,
                &avail,
                Some(log_path.clone()),
                Rc::new(move || now),
                |_, _| {},
                |_| {},
                move |u| updates_cb.borrow_mut().push(u),
            );
            handle.dialog.present(Some(&widgets.window));

            // Row explicitly exposes file path and current footprint.
            let initial_sub = handle
                .run_log_file_row
                .subtitle()
                .map(|s| s.to_string())
                .unwrap_or_default();
            assert!(initial_sub.contains("runs.jsonl"), "subtitle must show path: {initial_sub}");
            assert!(initial_sub.contains("2 runs"), "subtitle must show count: {initial_sub}");
            assert!(!handle.run_log_trim_button.get_visible());
            assert!(handle.run_log_clear_button.is_sensitive());

            // Enable/Disable toggle disables retention ComboRow and shows Paused without deleting file.
            handle.run_log_switch.set_active(false);
            assert!(!handle.run_log_retention_row.is_sensitive());
            assert!(log_path.exists());
            let paused_sub = handle
                .run_log_file_row
                .subtitle()
                .map(|s| s.to_string())
                .unwrap_or_default();
            assert!(paused_sub.contains("Paused"), "disabled log should note Paused: {paused_sub}");
            handle.run_log_switch.set_active(true);
            assert!(handle.run_log_retention_row.is_sensitive());

            // Lowering 1 year (index 3) -> 30 days (index 0) prompts with exact 275 extra days & path.
            assert_eq!(handle.run_log_retention_row.selected(), 3);
            handle.run_log_retention_row.set_selected(0);
            let trim_dlg = handle
                .last_trim_dialog
                .borrow()
                .clone()
                .expect("lowering retention with older entries must show trim dialog");
            let body = trim_dlg.body().to_string();
            assert!(body.contains("runs.jsonl"), "trim dialog must name file: {body}");
            assert!(body.contains("275 extra days"), "trim dialog must report 275 extra days: {body}");

            // Cancel reverts dropdown back to 1 year (index 3) and leaves file intact.
            trim_dlg.emit_by_name::<()>("response", &[&"cancel"]);
            assert_eq!(handle.run_log_retention_row.selected(), 3);
            assert_eq!(run_log::read_recent_runs(&log_path, 10).len(), 2);

            // Lower again -> Keep for Now saves 30d + preserve_before_ts and reveals inline Trim Now.
            handle.run_log_retention_row.set_selected(0);
            let trim_dlg2 = handle.last_trim_dialog.borrow().clone().unwrap();
            trim_dlg2.emit_by_name::<()>("response", &[&"keep"]);
            let last_u = updates.borrow().last().copied().unwrap();
            assert_eq!(last_u.retention_days, 30);
            assert!(last_u.preserve_before_ts.is_some());
            assert_eq!(run_log::read_recent_runs(&log_path, 10).len(), 2);
            assert!(handle.run_log_trim_button.get_visible());

            // Clicking inline Trim Now chops older entry cleanly and clears preserve marker.
            handle.run_log_trim_button.emit_clicked();
            let last_u2 = updates.borrow().last().copied().unwrap();
            assert_eq!(last_u2.preserve_before_ts, None);
            assert_eq!(run_log::read_recent_runs(&log_path, 10).len(), 1);
            assert!(!handle.run_log_trim_button.get_visible());

            // Clear button prompts with exact file path and deletes log on confirmation.
            handle.run_log_clear_button.emit_clicked();
            let clear_dlg = handle
                .last_clear_dialog
                .borrow()
                .clone()
                .expect("clear button must show confirmation dialog");
            assert!(clear_dlg.body().contains("runs.jsonl"));
            clear_dlg.emit_by_name::<()>("response", &[&"clear"]);
            assert!(!log_path.exists());
            assert!(!handle.run_log_clear_button.is_sensitive());
        }

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_fail_closed_dispatch_and_operation_guards() {
        use fedora_updater::console::ConsoleBuffer;
        use fedora_updater::model::{ApplyMode, AuthPurpose, IdleScreen, Package, UpdateSource};
        use fedora_updater::orchestrator::WorkerMsg;
        use fedora_updater::state::{AppState, Event, Phase, RunningState, TransitionError};
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::time::Instant;

        let make_pkg = |name: &str| Package::new_dnf(name, "x86_64", "1.0-1.fc44", "updates");
        let ready_pkgs = vec![make_pkg("alpha"), make_pkg("beta"), make_pkg("gamma")];

        let widgets = super::Widgets::for_test();
        let console = Rc::new(RefCell::new(ConsoleBuffer::new(100)));
        console
            .borrow_mut()
            .push_committed_tagged("dnf", "keep me");
        let sentinel_time = Instant::now();
        let sentinel_cursor = Some((PathBuf::from("/tmp/sentinel"), 42u64));
        widgets.last_output.set(Some(sentinel_time));
        *widgets.cache_cursor.borrow_mut() = sentinel_cursor.clone();

        let (tx, rx) = async_channel::unbounded::<WorkerMsg>();

        // 1) Ready: rejected StartSelectiveApply (stale IDs and empty IDs) must NOT clear UI,
        //    fall through to all 3 Ready packages, or spawn a worker.
        let ready_state = Rc::new(RefCell::new(AppState {
            phase: Phase::Ready {
                packages: ready_pkgs.clone(),
                soft_errors: vec![],
            },
            ..Default::default()
        }));

        let err = super::dispatch(
            &ready_state,
            &console,
            &widgets,
            Event::StartSelectiveApply {
                selected_ids: vec!["dnf:nonexistent.x86_64:1.0".into()],
                mode: ApplyMode::Live,
            },
            false,
        )
        .unwrap_err();
        assert!(matches!(err, TransitionError::Invalid { .. }));

        for bad_ids in [
            vec!["dnf:nonexistent.x86_64:1.0".to_string()],
            Vec::<String>::new(),
        ] {
            super::begin_apply_selected(
                &ready_state,
                &console,
                &widgets,
                tx.clone(),
                bad_ids,
                ApplyMode::Live,
            );
            match &ready_state.borrow().phase {
                Phase::Ready { packages, .. } => assert_eq!(packages, &ready_pkgs),
                other => panic!("expected Phase::Ready untouched, got {other:?}"),
            }
            assert!(console.borrow().full_text().contains("keep me"));
            assert_eq!(widgets.last_output.get(), Some(sentinel_time));
            assert_eq!(*widgets.cache_cursor.borrow(), sentinel_cursor);
            assert_eq!(tx.sender_count(), 1);
            assert!(rx.try_recv().is_err());
        }

        // 2) Running: begin_apply (Live & DownloadOnly) and start_check (both then_apply flags,
        //    including with all sources disabled) must abort before touching state or spawning work.
        let mut running = RunningState::new(vec![make_pkg("kernel")]);
        running.current_source = Some(UpdateSource::Dnf);
        let running_phase = Phase::Running(running);
        let running_state = Rc::new(RefCell::new(AppState {
            phase: running_phase.clone(),
            ..Default::default()
        }));

        for mode in [ApplyMode::Live, ApplyMode::DownloadOnly] {
            widgets.apply_mode.set(mode);
            super::begin_apply(&running_state, &console, &widgets, tx.clone());
            assert_eq!(running_state.borrow().phase, running_phase);
            assert!(console.borrow().full_text().contains("keep me"));
            assert_eq!(widgets.last_output.get(), Some(sentinel_time));
            assert_eq!(*widgets.cache_cursor.borrow(), sentinel_cursor);
            assert_eq!(tx.sender_count(), 1);
            assert!(rx.try_recv().is_err());
        }
        widgets.apply_mode.set(ApplyMode::Live);

        for then_apply in [false, true] {
            super::start_check(&running_state, &console, &widgets, tx.clone(), then_apply);
            assert_eq!(running_state.borrow().phase, running_phase);
            assert!(console.borrow().full_text().contains("keep me"));
            assert_eq!(widgets.last_output.get(), Some(sentinel_time));
            assert_eq!(*widgets.cache_cursor.borrow(), sentinel_cursor);
            assert_eq!(tx.sender_count(), 1);
            assert!(rx.try_recv().is_err());
        }

        // Even with all sources disabled, start_check during Running must NOT emit Event::Fail.
        {
            let mut prefs = widgets.prefs.borrow_mut();
            for src in UpdateSource::ALL {
                prefs.set_source_enabled(src.pref_key(), false);
            }
        }
        super::start_check(&running_state, &console, &widgets, tx.clone(), false);
        assert_eq!(running_state.borrow().phase, running_phase);
        assert!(console.borrow().full_text().contains("keep me"));
        assert_eq!(tx.sender_count(), 1);
        assert!(rx.try_recv().is_err());
        {
            let mut prefs = widgets.prefs.borrow_mut();
            *prefs = super::super::prefs::UiPrefs::default();
        }

        // 3) Authenticating & Checking: start_check must leave phase and console untouched.
        for in_flight_phase in [
            Phase::Authenticating {
                purpose: AuthPurpose::Check,
                packages: vec![],
                last_checked: None,
            },
            Phase::Authenticating {
                purpose: AuthPurpose::Apply,
                packages: vec![make_pkg("kernel")],
                last_checked: None,
            },
            Phase::Checking {
                packages_so_far: vec![],
                soft_errors: vec![],
                checked_sources: vec![],
            },
        ] {
            let st = Rc::new(RefCell::new(AppState {
                phase: in_flight_phase.clone(),
                ..Default::default()
            }));
            super::start_check(&st, &console, &widgets, tx.clone(), false);
            assert_eq!(st.borrow().phase, in_flight_phase);
            assert!(console.borrow().full_text().contains("keep me"));
            assert_eq!(tx.sender_count(), 1);
            assert!(rx.try_recv().is_err());
        }

        // 4) Idle(Fresh): begin_apply (Live & DownloadOnly) and begin_apply_selected must fail closed.
        let idle_state = Rc::new(RefCell::new(AppState::default()));
        for mode in [ApplyMode::Live, ApplyMode::DownloadOnly] {
            widgets.apply_mode.set(mode);
            super::begin_apply(&idle_state, &console, &widgets, tx.clone());
            assert_eq!(idle_state.borrow().phase, Phase::Idle(IdleScreen::Fresh));
            assert!(console.borrow().full_text().contains("keep me"));
            assert_eq!(widgets.last_output.get(), Some(sentinel_time));
            assert_eq!(*widgets.cache_cursor.borrow(), sentinel_cursor);
            assert_eq!(tx.sender_count(), 1);
            assert!(rx.try_recv().is_err());
        }
        widgets.apply_mode.set(ApplyMode::Live);
        super::begin_apply_selected(
            &idle_state,
            &console,
            &widgets,
            tx.clone(),
            vec![ready_pkgs[0].id.clone()],
            ApplyMode::Live,
        );
        assert_eq!(idle_state.borrow().phase, Phase::Idle(IdleScreen::Fresh));
        assert!(console.borrow().full_text().contains("keep me"));
        assert_eq!(tx.sender_count(), 1);
        assert!(rx.try_recv().is_err());

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }

    fn verify_apply_mode_menu_gating_for_cli_dnf() {
        use fedora_updater::model::{ApplyMode, Package, UpdateSource};
        use fedora_updater::state::{AppState, Phase};
        use gtk::prelude::*;
        use std::cell::RefCell;
        use std::rc::Rc;

        fn split_menu_items(split: &libadwaita::SplitButton) -> Vec<(String, String)> {
            let menu_model = split
                .menu_model()
                .expect("ready_split_update menu-model should be set");
            let section = menu_model
                .item_link(0, gtk::gio::MENU_LINK_SECTION)
                .expect("ready_split_update menu-model should contain a section");
            (0..section.n_items())
                .map(|idx| {
                    let label = section
                        .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_LABEL, None)
                        .and_then(|v| v.str().map(str::to_string))
                        .unwrap_or_default();
                    let target = section
                        .item_attribute_value(idx, gtk::gio::MENU_ATTRIBUTE_TARGET, None)
                        .and_then(|v| v.str().map(str::to_string))
                        .unwrap_or_default();
                    (label, target)
                })
                .collect()
        }

        let widgets = super::Widgets::for_test();
        let console = Rc::new(RefCell::new(fedora_updater::console::ConsoleBuffer::new(32)));
        let openssl = Package::new_dnf("openssl", "x86_64", "3.2.2-3.fc44", "updates");
        let vim = Package::new_dnf("vim-enhanced", "x86_64", "9.1.0-1.fc44", "updates");
        let state = Rc::new(RefCell::new(AppState {
            phase: Phase::Ready {
                packages: vec![openssl, vim],
                soft_errors: vec![],
            },
            ..Default::default()
        }));
        super::wire_observatory_views(&widgets, &state, &console);
        let apply_mode_action =
            gtk::gio::prelude::ActionMapExt::lookup_action(&widgets.window, "apply-mode")
                .expect("win.apply-mode action should be registered");

        // 1) With native dnf5daemon available: full 4-item Standard menu.
        widgets.native_dnf_available.set(true);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Update All".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
                ("Prepare Offline Update".into(), "offline".into()),
                ("Download Only".into(), "download-only".into()),
            ]
        );

        // 2) Select OfflineOnReboot while native is true, then flip native to false -> resets to Live + 2-item menu.
        WidgetExt::activate_action(
            &widgets.window,
            "win.apply-mode",
            Some(&"offline".to_variant()),
        )
        .unwrap();
        assert_eq!(widgets.apply_mode.get(), ApplyMode::OfflineOnReboot);

        widgets.native_dnf_available.set(false);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert_eq!(widgets.apply_mode.get(), ApplyMode::Live);
        assert_eq!(
            apply_mode_action
                .state()
                .and_then(|v| v.str().map(str::to_string))
                .as_deref(),
            Some("live")
        );
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Update All".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
            ]
        );

        // 3) Select DownloadOnly while native is true, then flip native to false -> resets to Live + 2-item menu.
        widgets.native_dnf_available.set(true);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        WidgetExt::activate_action(
            &widgets.window,
            "win.apply-mode",
            Some(&"download-only".to_variant()),
        )
        .unwrap();
        assert_eq!(widgets.apply_mode.get(), ApplyMode::DownloadOnly);

        widgets.native_dnf_available.set(false);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert_eq!(widgets.apply_mode.get(), ApplyMode::Live);
        assert_eq!(
            apply_mode_action
                .state()
                .and_then(|v| v.str().map(str::to_string))
                .as_deref(),
            Some("live")
        );
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Update All".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
            ]
        );

        // 4) Directly activating offline/download-only while native DNF is unavailable clamps back to Live.
        for bad in ["offline", "download-only"] {
            WidgetExt::activate_action(&widgets.window, "win.apply-mode", Some(&bad.to_variant()))
                .unwrap();
            assert_eq!(widgets.apply_mode.get(), ApplyMode::Live);
            assert_eq!(
                apply_mode_action
                    .state()
                    .and_then(|v| v.str().map(str::to_string))
                    .as_deref(),
                Some("live")
            );
        }

        // 5) Flipping native DNF back on restores the 4-item Standard menu.
        widgets.native_dnf_available.set(true);
        super::render(&state.borrow(), &console.borrow(), &widgets);
        assert_eq!(
            split_menu_items(&widgets.ready_split_update),
            vec![
                ("Update All".into(), "live".into()),
                ("Update & Restart".into(), "live-reboot".into()),
                ("Prepare Offline Update".into(), "offline".into()),
                ("Download Only".into(), "download-only".into()),
            ]
        );

        // 6) Non-selectable Firmware-only Ready resets stale DownloadOnly / OfflineOnReboot to Live.
        let mut fw_pkg = Package::new_dnf("UEFI dbx", "", "20241101", "fwupd");
        fw_pkg.source = UpdateSource::Firmware;
        *state.borrow_mut() = AppState {
            phase: Phase::Ready {
                packages: vec![fw_pkg],
                soft_errors: vec![],
            },
            ..Default::default()
        };
        widgets.native_fwupd_available.set(false);
        for stale in [ApplyMode::DownloadOnly, ApplyMode::OfflineOnReboot] {
            widgets.apply_mode.set(stale);
            super::render(&state.borrow(), &console.borrow(), &widgets);
            assert!(!widgets.ready_queue.is_selectable());
            assert_eq!(widgets.apply_mode.get(), ApplyMode::Live);
            assert_eq!(
                apply_mode_action
                    .state()
                    .and_then(|v| v.str().map(str::to_string))
                    .as_deref(),
                Some("live")
            );
        }

        gtk::prelude::GtkWindowExt::destroy(&widgets.window);
    }
}
