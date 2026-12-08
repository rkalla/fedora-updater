//! Native Libadwaita Preferences dialog (`Ctrl+,`) for enabling/disabling update sources.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use libadwaita::prelude::*;

use fedora_updater::backend::hooks::{CustomHook, HOOK_TEMPLATES};
use fedora_updater::model::{format_bytes, SourceCategory, UpdateSource};
use fedora_updater::orchestrator::{SourceAvailability, SourceConfig};
use fedora_updater::run_log::{
    self, format_clear_dialog_body, format_log_status_subtitle, format_trim_dialog_body,
    normalize_retention_days, retention_preset_label, LOG_RETENTION_PRESETS,
};

use super::prefs;

type ToggleSourceCb = Rc<dyn Fn(&str, bool)>;
type HooksChangedCb = Rc<dyn Fn(&[CustomHook])>;
type RunLogChangedCb = Rc<dyn Fn(RunLogPrefsUpdate)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLogPrefsUpdate {
    pub enabled: bool,
    pub retention_days: u32,
    pub preserve_before_ts: Option<i64>,
}

pub struct PreferencesHandle {
    pub dialog: libadwaita::PreferencesDialog,
    #[cfg(test)]
    pub switches: BTreeMap<String, libadwaita::SwitchRow>,
    #[cfg(test)]
    pub all_disabled_group: libadwaita::PreferencesGroup,
    #[cfg(test)]
    pub custom_hooks_group: libadwaita::PreferencesGroup,
    #[cfg(test)]
    pub add_hook_button: gtk::Button,
    #[cfg(test)]
    pub hook_switches: Rc<RefCell<Vec<libadwaita::SwitchRow>>>,
    #[cfg(test)]
    pub hook_delete_buttons: Rc<RefCell<Vec<gtk::Button>>>,
    #[cfg(test)]
    pub run_log_switch: libadwaita::SwitchRow,
    #[cfg(test)]
    pub run_log_retention_row: libadwaita::ComboRow,
    #[cfg(test)]
    pub run_log_file_row: libadwaita::ActionRow,
    #[cfg(test)]
    pub run_log_trim_button: gtk::Button,
    #[cfg(test)]
    pub run_log_clear_button: gtk::Button,
    #[cfg(test)]
    pub last_trim_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>>,
    #[cfg(test)]
    pub last_clear_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>>,
}

#[cfg(test)]
pub fn build_preferences_dialog(
    current_prefs: &prefs::UiPrefs,
    availability: &BTreeMap<String, SourceAvailability>,
    on_toggle: impl Fn(&str, bool) + 'static,
    on_hooks_changed: impl Fn(&[CustomHook]) + 'static,
) -> PreferencesHandle {
    build_preferences_dialog_with_log(
        current_prefs,
        availability,
        run_log::default_log_path(),
        Rc::new(run_log::unix_now_secs),
        on_toggle,
        on_hooks_changed,
        |_| {},
    )
}

pub fn build_preferences_dialog_with_log(
    current_prefs: &prefs::UiPrefs,
    availability: &BTreeMap<String, SourceAvailability>,
    log_path: Option<PathBuf>,
    now_fn: Rc<dyn Fn() -> i64>,
    on_toggle: impl Fn(&str, bool) + 'static,
    on_hooks_changed: impl Fn(&[CustomHook]) + 'static,
    on_run_log_changed: impl Fn(RunLogPrefsUpdate) + 'static,
) -> PreferencesHandle {
    let dialog = libadwaita::PreferencesDialog::builder()
        .title("Preferences")
        .build();

    let page = libadwaita::PreferencesPage::builder()
        .title("Update Sources")
        .icon_name("system-software-install-symbolic")
        .build();

    let all_disabled_group = libadwaita::PreferencesGroup::new();
    let warning_row = libadwaita::ActionRow::builder()
        .title("All update sources are disabled")
        .subtitle("Enable at least one update source to check for updates.")
        .activatable(false)
        .build();
    warning_row.add_css_class("inspector-warning-card");
    let warn_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    warn_icon.set_valign(gtk::Align::Center);
    warning_row.add_prefix(&warn_icon);
    all_disabled_group.add(&warning_row);
    let ostree_booted = availability.contains_key("rpm-ostree") && !availability.contains_key("dnf");
    all_disabled_group.set_visible(
        current_prefs
            .source_config()
            .all_disabled_for_host(ostree_booted),
    );
    page.add(&all_disabled_group);

    let config_state: Rc<RefCell<SourceConfig>> =
        Rc::new(RefCell::new(current_prefs.source_config()));
    let on_toggle: ToggleSourceCb = Rc::new(on_toggle);
    let pref_sources = UpdateSource::pref_sources_for_host(ostree_booted);
    #[cfg(test)]
    let mut switches = BTreeMap::new();

    for &category in SourceCategory::ALL {
        let cat_sources: Vec<UpdateSource> = pref_sources
            .iter()
            .copied()
            .filter(|src| src.category() == category)
            .collect();
        if cat_sources.is_empty() {
            continue;
        }

        let escaped_title = gtk::glib::markup_escape_text(category.label());
        let group = libadwaita::PreferencesGroup::builder()
            .title(escaped_title.as_str())
            .build();

        for src in cat_sources {
            let key = src.pref_key();
            let subtitle = availability
                .get(key)
                .map(|info| info.subtitle.as_str())
                .unwrap_or_else(|| {
                    if src.is_opt_in() {
                        "Updates installed containers when enabled"
                    } else {
                        "Installed"
                    }
                });
            let escaped_pref_title = gtk::glib::markup_escape_text(src.pref_title());
            let escaped_subtitle = gtk::glib::markup_escape_text(subtitle);
            let row = libadwaita::SwitchRow::builder()
                .name(format!("pref-source:{key}"))
                .title(escaped_pref_title.as_str())
                .subtitle(escaped_subtitle.as_str())
                .active(current_prefs.is_source_enabled(key))
                .build();

            let config_state = config_state.clone();
            let all_disabled_group = all_disabled_group.clone();
            let on_toggle = on_toggle.clone();
            row.connect_active_notify(move |switch_row| {
                let enabled = switch_row.is_active();
                {
                    let mut guard = config_state.borrow_mut();
                    if enabled {
                        guard.enable(key);
                    } else {
                        guard.disable(key);
                    }
                    all_disabled_group.set_visible(guard.all_disabled_for_host(ostree_booted));
                }
                on_toggle(key, enabled);
            });

            #[cfg(test)]
            switches.insert(key.to_string(), row.clone());
            group.add(&row);
        }

        page.add(&group);
    }

    let on_hooks_changed: HooksChangedCb = Rc::new(on_hooks_changed);
    let hooks_state: Rc<RefCell<Vec<CustomHook>>> =
        Rc::new(RefCell::new(current_prefs.custom_hooks.clone()));
    let rendered_hook_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::new(RefCell::new(Vec::new()));
    let hook_switches: Rc<RefCell<Vec<libadwaita::SwitchRow>>> =
        Rc::new(RefCell::new(Vec::new()));
    let hook_delete_buttons: Rc<RefCell<Vec<gtk::Button>>> = Rc::new(RefCell::new(Vec::new()));

    let add_hook_content = libadwaita::ButtonContent::builder()
        .icon_name("list-add-symbolic")
        .label("Add Hook")
        .build();
    let add_hook_button = gtk::Button::builder()
        .name("add-hook-button")
        .child(&add_hook_content)
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .build();
    add_hook_button.set_tooltip_text(Some("Add an unprivileged custom update hook"));
    add_hook_button.update_property(&[gtk::accessible::Property::Label("Add Hook")]);

    let custom_hooks_group = libadwaita::PreferencesGroup::builder()
        .title("Custom Hooks")
        .description("Custom hooks run strictly as your user account and never request administrator privileges.")
        .header_suffix(&add_hook_button)
        .build();

    let hook_ctx = HookUiContext {
        dialog: dialog.clone(),
        group: custom_hooks_group.clone(),
        rendered_rows: rendered_hook_rows,
        hook_switches: hook_switches.clone(),
        hook_delete_buttons: hook_delete_buttons.clone(),
        hooks_state: hooks_state.clone(),
        config_state,
        all_disabled_group: all_disabled_group.clone(),
        on_hooks_changed,
        ostree_booted,
    };

    {
        let hook_ctx = hook_ctx.clone();
        add_hook_button.connect_clicked(move |_| {
            present_hook_editor(&hook_ctx, None);
        });
    }

    rebuild_hook_rows(&hook_ctx);
    page.add(&custom_hooks_group);

    let run_log_ui = build_run_log_group(
        &dialog,
        current_prefs,
        log_path,
        now_fn,
        Rc::new(on_run_log_changed),
    );
    page.add(&run_log_ui.group);

    dialog.add(&page);

    PreferencesHandle {
        dialog,
        #[cfg(test)]
        switches,
        #[cfg(test)]
        all_disabled_group,
        #[cfg(test)]
        custom_hooks_group,
        #[cfg(test)]
        add_hook_button,
        #[cfg(test)]
        hook_switches,
        #[cfg(test)]
        hook_delete_buttons,
        #[cfg(test)]
        run_log_switch: run_log_ui.enabled_switch,
        #[cfg(test)]
        run_log_retention_row: run_log_ui.retention_row,
        #[cfg(test)]
        run_log_file_row: run_log_ui.file_row,
        #[cfg(test)]
        run_log_trim_button: run_log_ui.trim_button,
        #[cfg(test)]
        run_log_clear_button: run_log_ui.clear_button,
        #[cfg(test)]
        last_trim_dialog: run_log_ui.last_trim_dialog,
        #[cfg(test)]
        last_clear_dialog: run_log_ui.last_clear_dialog,
    }
}

pub fn present_preferences_dialog(
    parent: &impl IsA<gtk::Widget>,
    current_prefs: &prefs::UiPrefs,
    availability: &BTreeMap<String, SourceAvailability>,
    on_toggle: impl Fn(&str, bool) + 'static,
    on_hooks_changed: impl Fn(&[CustomHook]) + 'static,
    on_run_log_changed: impl Fn(RunLogPrefsUpdate) + 'static,
) -> PreferencesHandle {
    let handle = build_preferences_dialog_with_log(
        current_prefs,
        availability,
        run_log::default_log_path(),
        Rc::new(run_log::unix_now_secs),
        on_toggle,
        on_hooks_changed,
        on_run_log_changed,
    );
    handle.dialog.present(Some(parent));
    handle
}

struct RunLogGroupHandles {
    group: libadwaita::PreferencesGroup,
    #[cfg_attr(not(test), allow(dead_code))]
    enabled_switch: libadwaita::SwitchRow,
    #[cfg_attr(not(test), allow(dead_code))]
    retention_row: libadwaita::ComboRow,
    #[cfg_attr(not(test), allow(dead_code))]
    file_row: libadwaita::ActionRow,
    #[cfg_attr(not(test), allow(dead_code))]
    trim_button: gtk::Button,
    #[cfg_attr(not(test), allow(dead_code))]
    clear_button: gtk::Button,
    #[cfg(test)]
    last_trim_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>>,
    #[cfg(test)]
    last_clear_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>>,
}

#[derive(Clone)]
struct RunLogUiState {
    enabled: bool,
    retention_days: u32,
    preserve_before_ts: Option<i64>,
}

fn retention_options_for(current_days: u32) -> Vec<u32> {
    let normalized = normalize_retention_days(current_days);
    let mut presets: Vec<u32> = LOG_RETENTION_PRESETS.to_vec();
    if !presets.contains(&normalized) {
        presets.push(normalized);
        presets.sort_unstable();
    }
    presets
}

fn build_run_log_group(
    dialog: &libadwaita::PreferencesDialog,
    current_prefs: &prefs::UiPrefs,
    log_path: Option<PathBuf>,
    now_fn: Rc<dyn Fn() -> i64>,
    on_changed: RunLogChangedCb,
) -> RunLogGroupHandles {
    let group = libadwaita::PreferencesGroup::builder()
        .title("Diagnostics &amp; Run Log")
        .description("Compact local summary of each update check and install (no personal paths or hook commands).")
        .build();

    let state = Rc::new(RefCell::new(RunLogUiState {
        enabled: current_prefs.run_log_enabled,
        retention_days: normalize_retention_days(current_prefs.log_retention_days),
        preserve_before_ts: current_prefs.log_preserve_before_ts,
    }));

    let presets = Rc::new(retention_options_for(current_prefs.log_retention_days));
    let labels: Vec<String> = presets.iter().map(|&d| retention_preset_label(d)).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let initial_idx = presets
        .iter()
        .position(|&d| d == state.borrow().retention_days)
        .unwrap_or(0) as u32;

    let enabled_switch = libadwaita::SwitchRow::builder()
        .name("pref-run-log-enabled")
        .title("Save Run History Log")
        .subtitle("Record check and install summaries to help diagnose cache or backend issues")
        .active(state.borrow().enabled)
        .build();

    let retention_row = libadwaita::ComboRow::builder()
        .name("pref-run-log-retention")
        .title("Keep Entries For")
        .subtitle("Older entries are pruned automatically; capped at 2 MB max")
        .model(&gtk::StringList::new(&label_refs))
        .selected(initial_idx)
        .sensitive(state.borrow().enabled)
        .build();

    let file_row = libadwaita::ActionRow::builder()
        .name("pref-run-log-file")
        .title("Run Log File")
        .activatable(false)
        .build();

    let trim_button = gtk::Button::builder()
        .name("pref-run-log-trim")
        .label("Trim Now")
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .visible(false)
        .tooltip_text("Trim entries older than the selected retention limit")
        .build();

    let copy_path_button = gtk::Button::builder()
        .name("pref-run-log-copy")
        .icon_name("edit-copy-symbolic")
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .tooltip_text("Copy log file path")
        .sensitive(log_path.is_some())
        .build();
    copy_path_button.update_property(&[gtk::accessible::Property::Label("Copy log file path")]);

    let clear_button = gtk::Button::builder()
        .name("pref-run-log-clear")
        .icon_name("user-trash-symbolic")
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .tooltip_text("Clear run log")
        .sensitive(false)
        .build();
    clear_button.update_property(&[gtk::accessible::Property::Label("Clear run log")]);

    file_row.add_suffix(&trim_button);
    file_row.add_suffix(&copy_path_button);
    file_row.add_suffix(&clear_button);

    let display_path = Rc::new(
        log_path
            .as_deref()
            .map(run_log::display_log_path)
            .unwrap_or_else(|| "Unavailable (no XDG state or HOME directory)".to_string()),
    );

    let log_path_rc = Rc::new(log_path);
    let ignore_retention = Rc::new(Cell::new(false));
    #[cfg(test)]
    let last_trim_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>> = Rc::new(RefCell::new(None));
    #[cfg(test)]
    let last_clear_dialog: Rc<RefCell<Option<libadwaita::AlertDialog>>> = Rc::new(RefCell::new(None));

    let refresh_file_row: Rc<dyn Fn()> = {
        let log_path_rc = log_path_rc.clone();
        let display_path = display_path.clone();
        let now_fn = now_fn.clone();
        let state = state.clone();
        let file_row = file_row.clone();
        let trim_button = trim_button.clone();
        let clear_button = clear_button.clone();
        Rc::new(move || {
            let snap = state.borrow().clone();
            let analysis = match log_path_rc.as_deref() {
                Some(path) => run_log::inspect_log(path, snap.retention_days, now_fn()),
                None => run_log::TrimAnalysis {
                    retention_days: snap.retention_days,
                    ..Default::default()
                },
            };
            let plain = format_log_status_subtitle(&display_path, &analysis, snap.enabled);
            let escaped = glib::markup_escape_text(&plain);
            file_row.set_subtitle(escaped.as_str());
            trim_button.set_visible(log_path_rc.is_some() && analysis.has_trimmable_entries());
            clear_button.set_sensitive(
                log_path_rc.is_some()
                    && analysis.stats.exists
                    && (analysis.stats.entry_count > 0 || analysis.stats.file_bytes > 0),
            );
        })
    };

    refresh_file_row();

    // Enable/Disable toggle
    {
        let state = state.clone();
        let retention_row = retention_row.clone();
        let on_changed = on_changed.clone();
        let refresh = refresh_file_row.clone();
        enabled_switch.connect_active_notify(move |sw| {
            let active = sw.is_active();
            retention_row.set_sensitive(active);
            let update = {
                let mut guard = state.borrow_mut();
                guard.enabled = active;
                RunLogPrefsUpdate {
                    enabled: guard.enabled,
                    retention_days: guard.retention_days,
                    preserve_before_ts: guard.preserve_before_ts,
                }
            };
            on_changed(update);
            refresh();
        });
    }

    // Copy Path button
    {
        let log_path_rc = log_path_rc.clone();
        copy_path_button.connect_clicked(move |btn| {
            let Some(path) = log_path_rc.as_deref() else {
                return;
            };
            btn.clipboard().set_text(&path.display().to_string());
            btn.set_icon_name("object-select-symbolic");
            btn.set_tooltip_text(Some("Copied"));
            let btn = btn.clone();
            glib::timeout_add_local_once(Duration::from_millis(1600), move || {
                btn.set_icon_name("edit-copy-symbolic");
                btn.set_tooltip_text(Some("Copy log file path"));
            });
        });
    }

    // Inline Trim Now button (when user kept older entries or log exceeds retention)
    {
        let dialog = dialog.clone();
        let log_path_rc = log_path_rc.clone();
        let now_fn = now_fn.clone();
        let state = state.clone();
        let on_changed = on_changed.clone();
        let refresh = refresh_file_row.clone();
        trim_button.connect_clicked(move |_| {
            let Some(path) = log_path_rc.as_deref() else {
                return;
            };
            let days = state.borrow().retention_days;
            if let Ok(res) = run_log::trim_to_retention(path, days, now_fn()) {
                let update = {
                    let mut guard = state.borrow_mut();
                    guard.preserve_before_ts = None;
                    RunLogPrefsUpdate {
                        enabled: guard.enabled,
                        retention_days: guard.retention_days,
                        preserve_before_ts: None,
                    }
                };
                on_changed(update);
                refresh();
                let noun = if res.removed_entries == 1 {
                    "entry"
                } else {
                    "entries"
                };
                dialog.add_toast(libadwaita::Toast::new(&format!(
                    "Trimmed {} older {noun} ({} freed)",
                    res.removed_entries,
                    format_bytes(res.removed_bytes)
                )));
            }
        });
    }

    // Clear button with explicit path/size confirmation
    {
        let dialog = dialog.clone();
        let log_path_rc = log_path_rc.clone();
        let display_path = display_path.clone();
        let now_fn = now_fn.clone();
        let state = state.clone();
        let on_changed = on_changed.clone();
        let refresh = refresh_file_row.clone();
        #[cfg(test)]
        let last_clear_dialog = last_clear_dialog.clone();
        clear_button.connect_clicked(move |_| {
            let Some(path) = log_path_rc.as_deref() else {
                return;
            };
            let days = state.borrow().retention_days;
            let analysis = run_log::inspect_log(path, days, now_fn());
            let body = format_clear_dialog_body(&display_path, &analysis.stats);
            let alert = libadwaita::AlertDialog::new(Some("Clear Run History Log?"), Some(&body));
            alert.add_response("cancel", "Cancel");
            alert.add_response("clear", "Clear Log");
            alert.set_response_appearance("clear", libadwaita::ResponseAppearance::Destructive);
            alert.set_default_response(Some("cancel"));
            alert.set_close_response("cancel");

            let path_owned = path.to_path_buf();
            let state = state.clone();
            let on_changed = on_changed.clone();
            let refresh = refresh.clone();
            let dialog_toast = dialog.clone();
            alert.connect_response(None, move |_, resp| {
                if resp == "clear" && run_log::clear_log(&path_owned).is_ok() {
                    let update = {
                        let mut guard = state.borrow_mut();
                        guard.preserve_before_ts = None;
                        RunLogPrefsUpdate {
                            enabled: guard.enabled,
                            retention_days: guard.retention_days,
                            preserve_before_ts: None,
                        }
                    };
                    on_changed(update);
                    refresh();
                    dialog_toast.add_toast(libadwaita::Toast::new("Run history log cleared"));
                }
            });
            #[cfg(test)]
            {
                *last_clear_dialog.borrow_mut() = Some(alert.clone());
            }
            alert.present(Some(&dialog));
        });
    }

    // Retention ComboRow with intelligent trim prompt when lowered
    {
        let dialog = dialog.clone();
        let presets = presets.clone();
        let state = state.clone();
        let ignore_retention = ignore_retention.clone();
        let log_path_rc = log_path_rc.clone();
        let display_path = display_path.clone();
        let now_fn = now_fn.clone();
        let on_changed = on_changed.clone();
        let refresh = refresh_file_row.clone();
        #[cfg(test)]
        let last_trim_dialog = last_trim_dialog.clone();

        retention_row.connect_selected_notify(move |combo| {
            if ignore_retention.get() {
                return;
            }
            let idx = combo.selected() as usize;
            let Some(&new_days) = presets.get(idx) else {
                return;
            };
            let prev_days = state.borrow().retention_days;
            if new_days == prev_days {
                return;
            }

            let now = now_fn();
            let analysis = log_path_rc
                .as_deref()
                .map(|p| run_log::inspect_log(p, new_days, now));

            if new_days < prev_days {
                if let (Some(path), Some(analysis)) = (log_path_rc.as_deref(), analysis.as_ref()) {
                    if analysis.has_trimmable_entries() {
                        let body = format_trim_dialog_body(&display_path, analysis);
                        let alert = libadwaita::AlertDialog::new(
                            Some("Trim Older Run Logs?"),
                            Some(&body),
                        );
                        alert.add_response("cancel", "Cancel");
                        alert.add_response("keep", "Keep for Now");
                        alert.add_response("trim", "Trim Now");
                        alert.set_response_appearance(
                            "trim",
                            libadwaita::ResponseAppearance::Destructive,
                        );
                        alert.set_default_response(Some("trim"));
                        alert.set_close_response("cancel");

                        let prev_idx = presets
                            .iter()
                            .position(|&d| d == prev_days)
                            .unwrap_or(0) as u32;
                        let cutoff_ts = analysis.cutoff_ts;
                        let path_owned = path.to_path_buf();
                        let combo = combo.clone();
                        let ignore_retention = ignore_retention.clone();
                        let state = state.clone();
                        let now_fn = now_fn.clone();
                        let on_changed = on_changed.clone();
                        let refresh = refresh.clone();
                        let dialog_toast = dialog.clone();

                        alert.connect_response(None, move |_, resp| match resp {
                            "trim" => {
                                if let Ok(res) =
                                    run_log::trim_to_retention(&path_owned, new_days, now_fn())
                                {
                                    let update = {
                                        let mut guard = state.borrow_mut();
                                        guard.retention_days = new_days;
                                        guard.preserve_before_ts = None;
                                        RunLogPrefsUpdate {
                                            enabled: guard.enabled,
                                            retention_days: new_days,
                                            preserve_before_ts: None,
                                        }
                                    };
                                    on_changed(update);
                                    refresh();
                                    let noun = if res.removed_entries == 1 {
                                        "entry"
                                    } else {
                                        "entries"
                                    };
                                    dialog_toast.add_toast(libadwaita::Toast::new(&format!(
                                        "Trimmed {} older {noun} ({} freed)",
                                        res.removed_entries,
                                        format_bytes(res.removed_bytes)
                                    )));
                                }
                            }
                            "keep" => {
                                let update = {
                                    let mut guard = state.borrow_mut();
                                    guard.retention_days = new_days;
                                    guard.preserve_before_ts = Some(cutoff_ts);
                                    RunLogPrefsUpdate {
                                        enabled: guard.enabled,
                                        retention_days: new_days,
                                        preserve_before_ts: Some(cutoff_ts),
                                    }
                                };
                                on_changed(update);
                                refresh();
                            }
                            _ => {
                                ignore_retention.set(true);
                                combo.set_selected(prev_idx);
                                ignore_retention.set(false);
                            }
                        });
                        #[cfg(test)]
                        {
                            *last_trim_dialog.borrow_mut() = Some(alert.clone());
                        }
                        alert.present(Some(&dialog));
                        return;
                    }
                }
            }

            let clear_preserve = analysis
                .as_ref()
                .is_none_or(|a| !a.has_trimmable_entries());
            let update = {
                let mut guard = state.borrow_mut();
                guard.retention_days = new_days;
                if clear_preserve {
                    guard.preserve_before_ts = None;
                }
                RunLogPrefsUpdate {
                    enabled: guard.enabled,
                    retention_days: guard.retention_days,
                    preserve_before_ts: guard.preserve_before_ts,
                }
            };
            on_changed(update);
            refresh();
        });
    }

    group.add(&enabled_switch);
    group.add(&retention_row);
    group.add(&file_row);

    RunLogGroupHandles {
        group,
        enabled_switch,
        retention_row,
        file_row,
        trim_button,
        clear_button,
        #[cfg(test)]
        last_trim_dialog,
        #[cfg(test)]
        last_clear_dialog,
    }
}

#[derive(Clone)]
struct HookUiContext {
    dialog: libadwaita::PreferencesDialog,
    group: libadwaita::PreferencesGroup,
    rendered_rows: Rc<RefCell<Vec<gtk::Widget>>>,
    hook_switches: Rc<RefCell<Vec<libadwaita::SwitchRow>>>,
    hook_delete_buttons: Rc<RefCell<Vec<gtk::Button>>>,
    hooks_state: Rc<RefCell<Vec<CustomHook>>>,
    config_state: Rc<RefCell<SourceConfig>>,
    all_disabled_group: libadwaita::PreferencesGroup,
    on_hooks_changed: HooksChangedCb,
    ostree_booted: bool,
}

fn sync_hooks_change(ctx: &HookUiContext) {
    let snapshot = ctx.hooks_state.borrow().clone();
    {
        let mut cfg = ctx.config_state.borrow_mut();
        cfg.custom_hooks = snapshot.clone();
        ctx.all_disabled_group
            .set_visible(cfg.all_disabled_for_host(ctx.ostree_booted));
    }
    (ctx.on_hooks_changed)(&snapshot);
}

fn rebuild_hook_rows(ctx: &HookUiContext) {
    for old_row in ctx.rendered_rows.borrow_mut().drain(..) {
        ctx.group.remove(&old_row);
    }
    ctx.hook_switches.borrow_mut().clear();
    ctx.hook_delete_buttons.borrow_mut().clear();

    let hooks = ctx.hooks_state.borrow().clone();
    if hooks.is_empty() {
        let empty_row = libadwaita::ActionRow::builder()
            .name("custom-hook-empty-row")
            .title("No custom hooks configured")
            .subtitle("Add a user-space command such as cargo install-update or chezmoi update.")
            .activatable(false)
            .build();
        empty_row.add_css_class("dimmed");
        ctx.group.add(&empty_row);
        ctx.rendered_rows.borrow_mut().push(empty_row.upcast());
        return;
    }

    for (idx, hook) in hooks.into_iter().enumerate() {
        let subtitle_plain = match hook.check_command.as_deref() {
            Some(chk) => format!(
                "Check: {chk}  ·  Run: {} (current user only)",
                hook.apply_command
            ),
            None => format!(
                "Run: {}  ·  No check command (current user only)",
                hook.apply_command
            ),
        };
        let escaped_title = gtk::glib::markup_escape_text(&hook.name);
        let escaped_subtitle = gtk::glib::markup_escape_text(&subtitle_plain);

        let row = libadwaita::SwitchRow::builder()
            .name(format!("custom-hook:{idx}"))
            .title(escaped_title.as_str())
            .subtitle(escaped_subtitle.as_str())
            .active(hook.enabled)
            .build();

        let edit_btn = gtk::Button::builder()
            .icon_name("document-edit-symbolic")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .tooltip_text("Edit custom hook")
            .build();
        edit_btn.update_property(&[gtk::accessible::Property::Label("Edit custom hook")]);

        let delete_btn = gtk::Button::builder()
            .name(format!("delete-hook:{idx}"))
            .icon_name("user-trash-symbolic")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .tooltip_text("Remove custom hook")
            .build();
        delete_btn.update_property(&[gtk::accessible::Property::Label("Remove custom hook")]);

        row.add_suffix(&edit_btn);
        row.add_suffix(&delete_btn);

        {
            let ctx_toggle = ctx.clone();
            row.connect_active_notify(move |switch_row| {
                let enabled = switch_row.is_active();
                if let Some(entry) = ctx_toggle.hooks_state.borrow_mut().get_mut(idx) {
                    entry.enabled = enabled;
                }
                sync_hooks_change(&ctx_toggle);
            });
        }

        {
            let ctx_edit = ctx.clone();
            edit_btn.connect_clicked(move |_| {
                present_hook_editor(&ctx_edit, Some(idx));
            });
        }

        {
            let ctx_del = ctx.clone();
            delete_btn.connect_clicked(move |_| {
                {
                    let mut list = ctx_del.hooks_state.borrow_mut();
                    if idx < list.len() {
                        list.remove(idx);
                    }
                }
                sync_hooks_change(&ctx_del);
                rebuild_hook_rows(&ctx_del);
            });
        }

        ctx.group.add(&row);
        ctx.hook_switches.borrow_mut().push(row.clone());
        ctx.hook_delete_buttons.borrow_mut().push(delete_btn);
        ctx.rendered_rows.borrow_mut().push(row.upcast());
    }
}

pub(crate) struct HookEditorHandles {
    pub dialog: libadwaita::Dialog,
    #[cfg(test)]
    pub template_row: Option<libadwaita::ComboRow>,
    #[cfg(test)]
    pub name_entry: libadwaita::EntryRow,
    #[cfg(test)]
    pub check_entry: libadwaita::EntryRow,
    #[cfg(test)]
    pub apply_entry: libadwaita::EntryRow,
    #[cfg(test)]
    pub save_btn: gtk::Button,
}

pub(crate) fn build_hook_editor_dialog(
    existing: Option<&CustomHook>,
    on_save: impl Fn(CustomHook) + 'static,
) -> HookEditorHandles {
    let title = if existing.is_some() {
        "Edit Custom Hook"
    } else {
        "New Custom Hook"
    };
    let initial_enabled = existing.is_none_or(|h| h.enabled);

    let name_entry = libadwaita::EntryRow::builder()
        .title("Hook Name")
        .text(existing.map(|h| h.name.as_str()).unwrap_or(""))
        .build();
    let check_entry = libadwaita::EntryRow::builder()
        .title("Check Command (optional, exit 0 + output = updates available)")
        .text(
            existing
                .and_then(|h| h.check_command.as_deref())
                .unwrap_or(""),
        )
        .build();
    let apply_entry = libadwaita::EntryRow::builder()
        .title("Update Command (runs as your user account)")
        .text(existing.map(|h| h.apply_command.as_str()).unwrap_or(""))
        .build();

    let group = libadwaita::PreferencesGroup::builder()
        .description("Commands run unprivileged via `sh -c` under your user account and never request root or pkexec.")
        .build();

    #[cfg(test)]
    let mut template_row = None;
    if existing.is_none() {
        let mut labels = Vec::with_capacity(1 + HOOK_TEMPLATES.len());
        labels.push("Custom (blank)");
        for tpl in HOOK_TEMPLATES {
            labels.push(tpl.name);
        }
        let model = gtk::StringList::new(&labels);
        let combo = libadwaita::ComboRow::builder()
            .name("hook-template-combo")
            .title("Template")
            .subtitle("Start from a preset or enter your own command")
            .model(&model)
            .selected(0)
            .build();
        let name_fill = name_entry.clone();
        let check_fill = check_entry.clone();
        let apply_fill = apply_entry.clone();
        combo.connect_selected_notify(move |row| {
            let selected = row.selected();
            if selected == 0 {
                name_fill.set_text("");
                check_fill.set_text("");
                apply_fill.set_text("");
            } else if let Some(tpl) = HOOK_TEMPLATES.get((selected - 1) as usize) {
                name_fill.set_text(tpl.name);
                check_fill.set_text(tpl.check_command.unwrap_or(""));
                apply_fill.set_text(tpl.apply_command);
            }
        });
        group.add(&combo);
        #[cfg(test)]
        {
            template_row = Some(combo);
        }
    }

    group.add(&name_entry);
    group.add(&check_entry);
    group.add(&apply_entry);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.set_margin_top(12);
    content.set_margin_bottom(18);
    content.append(&group);

    let header = libadwaita::HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    let cancel_btn = gtk::Button::with_label("Cancel");
    let save_btn = gtk::Button::with_label("Save");
    save_btn.add_css_class("suggested-action");
    let valid_now = !name_entry.text().trim().is_empty() && !apply_entry.text().trim().is_empty();
    save_btn.set_sensitive(valid_now);
    header.pack_start(&cancel_btn);
    header.pack_end(&save_btn);

    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&content));

    let editor = libadwaita::Dialog::builder()
        .title(title)
        .content_width(480)
        .follows_content_size(true)
        .child(&toolbar)
        .build();

    {
        let name_val = name_entry.clone();
        let apply_val = apply_entry.clone();
        let save_btn = save_btn.clone();
        let update_valid = move || {
            let ok = !name_val.text().trim().is_empty() && !apply_val.text().trim().is_empty();
            save_btn.set_sensitive(ok);
        };
        let update_a = update_valid.clone();
        name_entry.connect_changed(move |_| update_a());
        apply_entry.connect_changed(move |_| update_valid());
    }

    {
        let editor = editor.clone();
        cancel_btn.connect_clicked(move |_| {
            editor.close();
        });
    }

    {
        let editor = editor.clone();
        let name_entry = name_entry.clone();
        let check_entry = check_entry.clone();
        let apply_entry = apply_entry.clone();
        save_btn.connect_clicked(move |_| {
            let check_raw = check_entry.text().to_string();
            let hook = CustomHook {
                name: name_entry.text().to_string(),
                check_command: if check_raw.trim().is_empty() {
                    None
                } else {
                    Some(check_raw)
                },
                apply_command: apply_entry.text().to_string(),
                enabled: initial_enabled,
            }
            .normalized();
            if hook.is_valid() {
                on_save(hook);
                editor.close();
            }
        });
    }

    HookEditorHandles {
        dialog: editor,
        #[cfg(test)]
        template_row,
        #[cfg(test)]
        name_entry,
        #[cfg(test)]
        check_entry,
        #[cfg(test)]
        apply_entry,
        #[cfg(test)]
        save_btn,
    }
}

fn present_hook_editor(ctx: &HookUiContext, edit_index: Option<usize>) {
    let existing = edit_index.and_then(|idx| ctx.hooks_state.borrow().get(idx).cloned());
    let ctx_save = ctx.clone();
    let editor = build_hook_editor_dialog(existing.as_ref(), move |hook| {
        {
            let mut list = ctx_save.hooks_state.borrow_mut();
            if let Some(idx) = edit_index.filter(|&i| i < list.len()) {
                list[idx] = hook;
            } else {
                list.push(hook);
            }
        }
        sync_hooks_change(&ctx_save);
        rebuild_hook_rows(&ctx_save);
    });
    editor.dialog.present(Some(&ctx.dialog));
}
