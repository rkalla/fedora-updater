//! GtkBuilder widget extraction, ApplyMode menu construction, and theme binding.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{Builder, Button, Label, ProgressBar, Stack, TextView, ToggleButton};
use libadwaita::{
    ApplicationWindow, Banner, BottomSheet, ExpanderRow, NavigationSplitView, PreferencesGroup,
    StatusPage, StyleManager, ToastOverlay, ToolbarView, WindowTitle,
};

use fedora_updater::backend::cleanup::{CleanupPlan, CleanupSource};
use fedora_updater::backend::logind::RebootWatcherHandle;
use fedora_updater::model::{ApplyMode, DetailView};
use fedora_updater::orchestrator::{default_source_availability, SourceAvailability, WorkCancel};
use fedora_updater::presenter::RebootMonitorState;

use super::super::{activity_log, charts, history, inspector, obj, prefs, queue_list, sidebar};

pub(super) const WINDOW_UI: &str = include_str!(concat!(env!("OUT_DIR"), "/window.ui"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyMenuKind {
    Standard,
    StandardCliDnf,
    MixedWithOstree,
    OstreeOnly,
}

#[derive(Clone)]
pub(super) struct CleanupCard {
    root: gtk::Box,
    pub(super) title: Label,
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

    pub(super) fn root(&self) -> &gtk::Box {
        &self.root
    }

    pub(super) fn action(&self) -> &Button {
        &self.action
    }

    pub(super) fn paint(&self, plan: Option<&CleanupPlan>, running: bool, show_on_page: bool) {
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
        self.subtitle.set_text(&format!(
            "{} · Requires confirmation before removing",
            sources.join(", ")
        ));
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

pub(super) fn build_apply_mode_menu(kind: ApplyMenuKind) -> gio::Menu {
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

pub(super) struct Widgets {
    pub(super) window: ApplicationWindow,
    pub(super) split_view: NavigationSplitView,
    pub(super) detail_toolbar: ToolbarView,
    pub(super) detail_view: Cell<DetailView>,
    pub(super) detail_view_stack: Stack,
    pub(super) back_to_updates_btn: Button,
    pub(super) inspector_split: libadwaita::OverlaySplitView,
    pub(super) inspector: inspector::PackageInspector,
    pub(super) inspected_id: RefCell<Option<String>>,
    pub(super) activity_log: activity_log::ActivityLogView,
    pub(super) history_view: history::HistoryView,
    pub(super) history_loaded: Cell<bool>,
    pub(super) ostree_booted: Cell<bool>,
    pub(super) native_dnf_available: Cell<bool>,
    pub(super) native_fwupd_available: Cell<bool>,
    pub(super) apply_mode: Cell<ApplyMode>,
    pub(super) apply_menu_kind: Cell<ApplyMenuKind>,
    pub(super) ready_has_ostree: Cell<bool>,
    pub(super) ready_has_dnf: Cell<bool>,
    pub(super) ready_ostree_only: Cell<bool>,
    pub(super) ignore_select_all: Cell<bool>,
    pub(super) source_filter: Cell<sidebar::SourceFilter>,
    #[cfg_attr(not(test), allow(dead_code))] // Verified by headless widget E2E tests.
    pub(super) ready_toolbar: ToolbarView,
    #[cfg_attr(not(test), allow(dead_code))] // Verified by headless widget E2E tests.
    pub(super) done_toolbar: ToolbarView,
    pub(super) window_title: WindowTitle,
    /// Un-narrowed subtitle. Header paint reads [`Widgets::narrow`] so a later render keeps it hidden.
    pub(super) header_subtitle: RefCell<String>,
    pub(super) compact: Cell<bool>,
    pub(super) narrow: Cell<bool>,
    pub(super) sidebar_open: Cell<bool>,
    pub(super) ignore_sidebar_toggle: Cell<bool>,
    pub(super) sidebar_toggle: ToggleButton,
    pub(super) sidebar_close_btn: Button,
    pub(super) sidebar: sidebar::Sidebar,
    pub(super) idle_cleanup_slot: gtk::Box,
    pub(super) done_cleanup_slot: gtk::Box,
    pub(super) idle_cleanup: CleanupCard,
    pub(super) done_cleanup: CleanupCard,
    pub(super) cleanup_plan: RefCell<Option<CleanupPlan>>,
    pub(super) cleanup_running: Cell<bool>,
    pub(super) cleanup_cancel: RefCell<Option<WorkCancel>>,
    pub(super) idle_upgrade_slot: gtk::Box,
    pub(super) ready_upgrade_slot: gtk::Box,
    pub(super) done_upgrade_slot: gtk::Box,
    pub(super) idle_upgrade: sidebar::UpgradeCard,
    pub(super) ready_upgrade: sidebar::UpgradeCard,
    pub(super) done_upgrade: sidebar::UpgradeCard,
    pub(super) release_upgrade_version: Cell<Option<u32>>,
    pub(super) release_upgrade_days: Cell<Option<u32>>,
    pub(super) sidebar_upgrade_allowed: Cell<bool>,
    pub(super) inline_upgrade_slot: Cell<sidebar::InlineUpgradeSlot>,
    pub(super) persist_prefs: Cell<bool>,
    pub(super) prefs: RefCell<prefs::UiPrefs>,
    pub(super) prefs_save_source: RefCell<Option<glib::SourceId>>,
    pub(super) source_availability: RefCell<BTreeMap<String, SourceAvailability>>,
    pub(super) header_refresh: Button,
    pub(super) stack: Stack,
    pub(super) toast: ToastOverlay,
    pub(super) idle_page: StatusPage,
    pub(super) idle_btn: Button,
    pub(super) idle_log: Button,
    /// True only on the first-run "Check for Updates" page, so Enter starts a check.
    pub(super) focus_idle_check: Cell<bool>,
    pub(super) auth_page: StatusPage,
    pub(super) auth_cancel: Button,
    pub(super) check_progress: ProgressBar,
    pub(super) check_progress_meta: Label,
    pub(super) check_progress_pct: Label,
    pub(super) check_list_header_clamp: libadwaita::Clamp,
    pub(super) check_list_scroll: gtk::ScrolledWindow,
    pub(super) check_queue: queue_list::QueueList,
    pub(super) ready_banner: Banner,
    pub(super) ready_filter_clamp: libadwaita::Clamp,
    pub(super) ready_selection_bar: libadwaita::Clamp,
    pub(super) ready_select_all: gtk::CheckButton,
    pub(super) ready_selection_summary: Label,
    pub(super) ready_search: gtk::SearchEntry,
    pub(super) ready_filter_status: Label,
    pub(super) ready_clear_filter: Button,
    pub(super) ready_empty_clear_btn: Button,
    pub(super) ready_list_stack: Stack,
    pub(super) ready_queue: queue_list::QueueList,
    pub(super) ready_update: Button,
    pub(super) ready_split_update: libadwaita::SplitButton,
    pub(super) run_stop: Button,
    pub(super) stage_download: Label,
    pub(super) stage_prepare: Label,
    pub(super) stage_install: Label,
    pub(super) stage_verify: Label,
    pub(super) run_stall: Banner,
    pub(super) run_progress: ProgressBar,
    pub(super) run_progress_meta: Label,
    pub(super) run_progress_pct: Label,
    pub(super) progress_ring: charts::ProgressRing,
    pub(super) now_playing_badge: Label,
    pub(super) now_playing_title: Label,
    pub(super) now_playing_subtitle: Label,
    pub(super) now_playing_size: Label,
    pub(super) now_playing_status_stack: Stack,
    pub(super) now_playing_status_icon: gtk::Image,
    pub(super) run_list_scroll: gtk::ScrolledWindow,
    pub(super) run_list_slot: gtk::Box,
    pub(super) run_queue: queue_list::QueueList,
    pub(super) run_completed_group: PreferencesGroup,
    pub(super) run_completed: ExpanderRow,
    pub(super) run_completed_rows: RefCell<Vec<gtk::Widget>>,
    pub(super) run_completed_keys: RefCell<Vec<String>>,
    pub(super) run_completed_user_open: Cell<bool>,
    pub(super) ignore_expand: Cell<bool>,
    pub(super) console_sheet: BottomSheet,
    pub(super) console_toggle: Button,
    pub(super) console_chevron: gtk::Image,
    pub(super) console_line: Label,
    pub(super) console_full: TextView,
    pub(super) console_copy_btn: Button,
    pub(super) console_close_btn: Button,
    pub(super) done_btn: Button,
    pub(super) done_retry_btn: Button,
    pub(super) done_summary_clamp: libadwaita::Clamp,
    pub(super) done_summary_detail: Label,
    pub(super) done_reboot_clamp: libadwaita::Clamp,
    pub(super) done_reboot_card: gtk::Box,
    pub(super) done_reboot_leading_stack: Stack,
    pub(super) done_reboot_icon: gtk::Image,
    pub(super) done_reboot_title: Label,
    pub(super) done_reboot_detail: Label,
    pub(super) done_reboot_cancel_btn: Button,
    pub(super) done_reboot_btn: Button,
    pub(super) done_problem_banner: Banner,
    pub(super) done_installed_header_clamp: libadwaita::Clamp,
    pub(super) done_installed_heading: Label,
    pub(super) done_installed_scroll: gtk::ScrolledWindow,
    pub(super) done_queue: queue_list::QueueList,
    pub(super) fail_page: StatusPage,
    pub(super) fail_retry: Button,
    /// Last byte from the backend, including a carriage-return redraw.
    /// `None` until this run paints the Running page, so auth time is not quiet time.
    pub(super) last_output: Cell<Option<Instant>>,
    pub(super) cache_cursor: RefCell<Option<(PathBuf, u64)>>,
    pub(super) notification_sent: Cell<bool>,
    pub(super) last_notification_title: RefCell<Option<String>>,
    pub(super) reboot_monitor: RefCell<RebootMonitorState>,
    pub(super) reboot_watcher: RefCell<Option<RebootWatcherHandle>>,
    pub(super) reboot_watcher_gen: Cell<u64>,
}

pub(super) fn set_accessible_label(widget: &impl IsA<gtk::Accessible>, label: &str) {
    widget.update_property(&[gtk::accessible::Property::Label(label)]);
}

pub(super) fn widgets_from_builder(builder: &Builder, window: ApplicationWindow) -> Rc<Widgets> {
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

pub(super) fn bind_style_manager(window: &ApplicationWindow) {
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

#[cfg(test)]
impl Widgets {
    pub(super) fn for_test() -> Rc<Self> {
        let builder = Builder::from_string(WINDOW_UI);
        let window: ApplicationWindow = obj(&builder, "window");
        widgets_from_builder(&builder, window)
    }
}
