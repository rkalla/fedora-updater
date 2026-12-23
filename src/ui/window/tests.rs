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
            && rest
                .as_bytes()
                .get("<object".len())
                .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t' | b'>' | b'/'))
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
    let mut ids = super::super::builder_ids_in_source(include_str!("widgets.rs"));
    let mod_ids = super::super::builder_ids_in_source(include_str!("mod.rs"));
    assert!(!ids.is_empty(), "widgets.rs must extract builder IDs");
    assert!(!mod_ids.is_empty(), "mod.rs must extract builder IDs");
    ids.extend(mod_ids);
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
    assert!(object_block(xml, "ready_toolbar")
        .contains("<property name=\"bottom-bar-style\">1</property>"));
    assert!(object_block(xml, "done_toolbar")
        .contains("<property name=\"bottom-bar-style\">1</property>"));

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
    for clamp_id in ["check_list_clamp", "ready_list_clamp", "done_list_clamp"] {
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
    assert!(!done_unmarked
        .subtitle()
        .unwrap_or_default()
        .contains("· System"));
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
    rows::append_expander(
        &exp,
        &exp_store,
        vec![rows::finished_row(&failed_pkg, true)],
    );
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
    assert_eq!(
        confirmed.get(),
        0,
        "cancel must not trigger confirm callback"
    );
    stale_dlg.emit_by_name::<()>("response", &[&"yes"]);
    assert_eq!(
        confirmed.get(),
        1,
        "confirm response must invoke callback once"
    );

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
    assert_eq!(
        widgets.idle_btn.label().as_deref(),
        Some("Check for Updates")
    );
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
    assert_eq!(
        widgets.auth_page.title().as_str(),
        "Authentication Required"
    );
    assert_eq!(widgets.window_title.title().as_str(), "Fedora Updater");
    assert_eq!(widgets.window_title.subtitle().as_str(), "Applying updates");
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
    assert_eq!(
        widgets.stack.visible_child_name().as_deref(),
        Some("checking")
    );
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
    assert!(widgets
        .window_title
        .subtitle()
        .contains("1 system · 1 apps"));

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
    assert_eq!(
        widgets.stack.visible_child_name().as_deref(),
        Some("running")
    );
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
    assert_eq!(widgets.now_playing_status_stack.transition_duration(), 150);
    assert_eq!(
        widgets
            .now_playing_status_stack
            .visible_child_name()
            .as_deref(),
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
        widgets
            .now_playing_status_stack
            .visible_child_name()
            .as_deref(),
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
        widgets
            .now_playing_status_stack
            .visible_child_name()
            .as_deref(),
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
        widgets
            .now_playing_status_stack
            .visible_child_name()
            .as_deref(),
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
        widgets
            .now_playing_status_stack
            .visible_child_name()
            .as_deref(),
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
            failure_reasons: vec!["System: Scriptlet error (triggerin, exit 1) for systemd".into()],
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
        assert_eq!(
            widgets.stack.visible_child_name().as_deref(),
            Some("failed")
        );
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
    super::dispatch(
        &state,
        &console,
        &widgets,
        Event::StartCheck { then_apply: false },
        false,
    )
    .expect("StartCheck");
    assert_eq!(widgets.stack.visible_child_name().as_deref(), Some("auth"));

    feed(WorkerMsg::SessionStarted);
    assert_eq!(
        widgets.stack.visible_child_name().as_deref(),
        Some("checking")
    );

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
    assert!(console
        .borrow()
        .full_text()
        .contains("Repositories loaded."));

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
    assert_eq!(
        widgets.stack.visible_child_name().as_deref(),
        Some("running")
    );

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
    feed(WorkerMsg::Event(Event::ApplyComplete {
        needs_reboot: true,
    }));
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
    assert!(super::cancel_pending_auto_reboot(
        &state, &console, &widgets
    ));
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
    super::dispatch(&state, &console, &widgets, Event::ResetToIdle, false).expect("ResetToIdle");
    assert_eq!(
        *widgets.reboot_monitor.borrow(),
        super::RebootMonitorState::default()
    );
    super::dispatch(
        &state,
        &console,
        &widgets,
        Event::StartCheck { then_apply: true },
        false,
    )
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
    use fedora_updater::model::{
        AuthPurpose, IdleScreen, Package, RetryAction, RunPass, UpdateSource,
    };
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
    provider.load_from_string(include_str!("../../style.css"));
    assert_eq!(
        parse_errors.get(),
        0,
        "style.css must parse cleanly in GTK4"
    );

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
        "128.2.0 · flathub · user · installs org.freedesktop.Platform.GL.nvidia-570-133-07".into();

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
    assert_eq!(fp_row.ext_tag().label().as_str(), "+ GL.nvidia-570-133-07");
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
    widgets.ready_queue.sync(
        &[
            kernel_updated,
            mesa_32,
            mesa_64,
            thunderbird.clone(),
            uefi.clone(),
        ],
        None,
        None,
    );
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
    assert_eq!(
        widgets.run_queue.selected_id().as_deref(),
        Some(thunderbird.id.as_str())
    );
    widgets.inspector.close_btn().emit_clicked();
    assert!(!widgets.inspector_split.shows_sidebar());
    assert!(widgets.run_queue.selected_id().is_none());

    // 5) Embedded Activity Log over ConsoleBuffer with \r redraw & ToggleGroup + search filtering.
    super::record_console_output(&console, &widgets, "dnf", "Repositories loaded.", false);
    super::record_console_output(&console, &widgets, "dnf", "[1/2] kernel 25%", true);
    super::record_console_output(&console, &widgets, "dnf", "[1/2] kernel 100%", false);
    super::record_console_output(
        &console,
        &widgets,
        "flatpak-user",
        "Thunderbird GL.nvidia",
        false,
    );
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
    assert_eq!(
        widgets.activity_log.active_filter(),
        LogSourceFilter::Flatpak
    );
    assert_eq!(
        widgets.activity_log.current_text(),
        "[flatpak-user] Thunderbird GL.nvidia"
    );
    widgets.activity_log.search_entry().set_text("no-match");
    assert_eq!(
        widgets
            .activity_log
            .content_stack()
            .visible_child_name()
            .as_deref(),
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

    use fedora_updater::backend::dnf_dbus::{HistoryEntry, HistoryPackageChange, HistorySource};
    use fedora_updater::console::ConsoleBuffer;
    use fedora_updater::model::{
        AdvisoryKind, ApplyMode, DetailView, Package, PackageAdvisory, PackageStatus, StageCount,
        UpdateSource,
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

    let apply_mode_action =
        gtk::gio::prelude::ActionMapExt::lookup_action(&widgets.window, "apply-mode")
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
        (
            "offline",
            ApplyMode::OfflineOnReboot,
            "Prepare Offline Update",
        ),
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
            failure_reasons: vec!["System: Scriptlet error (triggerin, exit 1) for systemd".into()],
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
        WorkerMsg::Event(Event::ApplyComplete { needs_reboot: true }),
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
    assert_eq!(
        widgets.history_view.active_filter(),
        HistorySourceFilter::System
    );
    assert_eq!(widgets.history_view.counts(), (1, 2));
    widgets.history_view.select_source_for_test("fwupd");
    assert_eq!(
        widgets.history_view.active_filter(),
        HistorySourceFilter::Firmware
    );
    assert_eq!(widgets.history_view.counts(), (1, 2));
    widgets.history_view.select_source_for_test("all");
    assert_eq!(
        widgets.history_view.active_filter(),
        HistorySourceFilter::All
    );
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
    let console = Rc::new(RefCell::new(fedora_updater::console::ConsoleBuffer::new(
        100,
    )));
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
    use fedora_updater::backend::cleanup::{CleanupItem, CleanupPlan, CleanupSource};
    use fedora_updater::backend::hooks::CustomHook;
    use fedora_updater::console::ConsoleBuffer;
    use fedora_updater::orchestrator::default_source_availability;
    use gtk::prelude::*;
    use libadwaita::prelude::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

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
    let plan = idle_cfg
        .sample_cleanup
        .clone()
        .expect("sample cleanup plan");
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
    assert!(super::super::prefs::UiPrefs::default()
        .custom_hooks
        .is_empty());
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
    assert_eq!(
        pref_handle.custom_hooks_group.title().as_str(),
        "Custom Hooks"
    );
    let mut add_btn_labels = Vec::new();
    collect_widget_labels(
        pref_handle.add_hook_button.upcast_ref(),
        &mut add_btn_labels,
    );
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
    assert_eq!(editor.apply_entry.text().as_str(), "uv tool upgrade --all");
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

    let edit_existing =
        super::super::preferences::build_hook_editor_dialog(Some(&templated), |_| {});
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
        use super::super::preferences::{build_preferences_dialog_with_log, RunLogPrefsUpdate};
        use fedora_updater::run_log::{
            self, RunKind, RunLogEntry, SourceRunStatus, SourceRunSummary, RUN_LOG_SCHEMA_VERSION,
        };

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
        run_log::append_and_maintain(
            &log_path,
            &make_entry(now - 305 * day),
            365,
            None,
            now - 305 * day,
        )
        .unwrap();
        run_log::append_and_maintain(
            &log_path,
            &make_entry(now - 5 * day),
            365,
            None,
            now - 5 * day,
        )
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
        assert!(
            initial_sub.contains("runs.jsonl"),
            "subtitle must show path: {initial_sub}"
        );
        assert!(
            initial_sub.contains("2 runs"),
            "subtitle must show count: {initial_sub}"
        );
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
        assert!(
            paused_sub.contains("Paused"),
            "disabled log should note Paused: {paused_sub}"
        );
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
        assert!(
            body.contains("runs.jsonl"),
            "trim dialog must name file: {body}"
        );
        assert!(
            body.contains("275 extra days"),
            "trim dialog must report 275 extra days: {body}"
        );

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
    console.borrow_mut().push_committed_tagged("dnf", "keep me");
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
    let console = Rc::new(RefCell::new(fedora_updater::console::ConsoleBuffer::new(
        32,
    )));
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
