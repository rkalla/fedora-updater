//! Standalone XDG JSON UI preferences persistence (zero GSettings schemas).
//!
//! `./bin/fedora-updater` is distributed as a portable single binary, so UI
//! window geometry and sidebar state are stored in
//! `$XDG_CONFIG_HOME/fedora-updater/ui.json` (falling back to
//! `$HOME/.config/fedora-updater/ui.json`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use fedora_updater::backend::hooks::CustomHook;
use fedora_updater::model::UpdateSource;
use fedora_updater::orchestrator::SourceConfig;
use fedora_updater::run_log::{normalize_retention_days, DEFAULT_LOG_RETENTION_DAYS};
use serde::{Deserialize, Serialize};

pub const DEFAULT_WINDOW_WIDTH: i32 = 960;
pub const DEFAULT_WINDOW_HEIGHT: i32 = 676;
pub const MIN_WINDOW_WIDTH: i32 = 360;
pub const MIN_WINDOW_HEIGHT: i32 = 360;
const MAX_WINDOW_EXTENT: i32 = 16_384;

const APP_CONFIG_DIR: &str = "fedora-updater";
const PREFS_FILE_NAME: &str = "ui.json";

fn normalize_key_set(keys: BTreeSet<String>) -> BTreeSet<String> {
    keys.into_iter()
        .map(|key| key.trim().to_ascii_lowercase())
        .filter(|key| !key.is_empty() && UpdateSource::is_known_pref_key(key))
        .collect()
}

fn default_true() -> bool {
    true
}

fn default_log_retention_days() -> u32 {
    DEFAULT_LOG_RETENTION_DAYS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPrefs {
    pub sidebar_open: bool,
    pub window_width: i32,
    pub window_height: i32,
    #[serde(default)]
    pub disabled_sources: BTreeSet<String>,
    #[serde(default)]
    pub enabled_opt_in_sources: BTreeSet<String>,
    #[serde(default)]
    pub custom_hooks: Vec<CustomHook>,
    #[serde(default = "default_true")]
    pub run_log_enabled: bool,
    #[serde(default = "default_log_retention_days")]
    pub log_retention_days: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_preserve_before_ts: Option<i64>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            window_width: DEFAULT_WINDOW_WIDTH,
            window_height: DEFAULT_WINDOW_HEIGHT,
            disabled_sources: BTreeSet::new(),
            enabled_opt_in_sources: BTreeSet::new(),
            custom_hooks: Vec::new(),
            run_log_enabled: true,
            log_retention_days: DEFAULT_LOG_RETENTION_DAYS,
            log_preserve_before_ts: None,
        }
    }
}

impl UiPrefs {
    /// Clamp out-of-range dimensions back to Observatory defaults while keeping
    /// the sidebar toggle, source keys, log retention, and normalized user hooks intact.
    pub fn normalized(self) -> Self {
        let window_width = if (MIN_WINDOW_WIDTH..=MAX_WINDOW_EXTENT).contains(&self.window_width) {
            self.window_width
        } else {
            DEFAULT_WINDOW_WIDTH
        };
        let window_height = if (MIN_WINDOW_HEIGHT..=MAX_WINDOW_EXTENT).contains(&self.window_height)
        {
            self.window_height
        } else {
            DEFAULT_WINDOW_HEIGHT
        };
        let custom_hooks = self
            .custom_hooks
            .into_iter()
            .map(|hook| hook.normalized())
            .filter(CustomHook::is_valid)
            .collect();
        Self {
            sidebar_open: self.sidebar_open,
            window_width,
            window_height,
            disabled_sources: normalize_key_set(self.disabled_sources),
            enabled_opt_in_sources: normalize_key_set(self.enabled_opt_in_sources),
            custom_hooks,
            run_log_enabled: self.run_log_enabled,
            log_retention_days: normalize_retention_days(self.log_retention_days),
            log_preserve_before_ts: self.log_preserve_before_ts.filter(|&ts| ts > 0),
        }
    }

    pub fn is_source_enabled(&self, pref_key: &str) -> bool {
        let normalized = pref_key.trim().to_ascii_lowercase();
        if UpdateSource::pref_key_is_opt_in(&normalized) {
            self.enabled_opt_in_sources.contains(&normalized)
                && !self.disabled_sources.contains(&normalized)
        } else {
            !self.disabled_sources.contains(&normalized)
        }
    }

    pub fn set_source_enabled(&mut self, pref_key: &str, enabled: bool) {
        let normalized = pref_key.trim().to_ascii_lowercase();
        if normalized.is_empty() || !UpdateSource::is_known_pref_key(&normalized) {
            return;
        }
        if UpdateSource::pref_key_is_opt_in(&normalized) {
            self.disabled_sources.remove(&normalized);
            if enabled {
                self.enabled_opt_in_sources.insert(normalized);
            } else {
                self.enabled_opt_in_sources.remove(&normalized);
            }
        } else if enabled {
            self.disabled_sources.remove(&normalized);
        } else {
            self.disabled_sources.insert(normalized);
        }
    }

    pub fn source_config(&self) -> SourceConfig {
        SourceConfig::from_prefs_with_hooks(
            self.disabled_sources.iter().cloned(),
            self.enabled_opt_in_sources.iter().cloned(),
            self.custom_hooks.clone(),
        )
    }
}

/// Resolve the XDG UI preferences file path from explicit environment values.
pub fn config_path_from(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(
            PathBuf::from(dir)
                .join(APP_CONFIG_DIR)
                .join(PREFS_FILE_NAME),
        );
    }
    if let Some(home_dir) = home.filter(|value| !value.is_empty()) {
        return Some(
            PathBuf::from(home_dir)
                .join(".config")
                .join(APP_CONFIG_DIR)
                .join(PREFS_FILE_NAME),
        );
    }
    None
}

pub fn default_config_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    config_path_from(xdg.as_deref(), home.as_deref())
}

pub fn persistence_disabled_from(preview: Option<&OsStr>, screenshot: Option<&OsStr>) -> bool {
    preview.is_some() || screenshot.is_some()
}

pub fn is_persistence_disabled() -> bool {
    let preview = std::env::var_os("FEDORA_UPDATER_PREVIEW");
    let screenshot = std::env::var_os("FEDORA_UPDATER_SCREENSHOT");
    persistence_disabled_from(preview.as_deref(), screenshot.as_deref())
}

/// Load preferences from `path`, silently falling back to defaults if missing
/// or corrupt.
pub fn load_from(path: &Path) -> UiPrefs {
    let Ok(raw) = fs::read_to_string(path) else {
        return UiPrefs::default();
    };
    serde_json::from_str::<UiPrefs>(&raw)
        .map(UiPrefs::normalized)
        .unwrap_or_default()
}

/// Persist preferences atomically via a sibling temp file and rename.
pub fn save_to(path: &Path, prefs: &UiPrefs) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let normalized = prefs.clone().normalized();
    let mut payload = serde_json::to_string_pretty(&normalized)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    payload.push('\n');

    let tmp_name = format!("{PREFS_FILE_NAME}.tmp.{}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);
    if let Err(err) = fs::write(&tmp_path, payload.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn load_if_enabled(path: Option<&Path>, disabled: bool) -> UiPrefs {
    if disabled {
        return UiPrefs::default();
    }
    path.map(load_from).unwrap_or_default()
}

pub fn save_if_enabled(path: Option<&Path>, prefs: &UiPrefs, disabled: bool) -> bool {
    if disabled {
        return false;
    }
    let Some(path) = path else {
        return false;
    };
    save_to(path, prefs).is_ok()
}

pub fn load() -> UiPrefs {
    let path = default_config_path();
    load_if_enabled(path.as_deref(), is_persistence_disabled())
}

pub fn save(prefs: &UiPrefs) -> bool {
    let path = default_config_path();
    save_if_enabled(path.as_deref(), prefs, is_persistence_disabled())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_observatory_desktop_geometry() {
        let prefs = UiPrefs::default();
        assert!(prefs.sidebar_open);
        assert_eq!(prefs.window_width, 960);
        assert_eq!(prefs.window_height, 676);
        assert!(prefs.disabled_sources.is_empty());
        assert!(prefs.enabled_opt_in_sources.is_empty());
        assert!(prefs.custom_hooks.is_empty());
        assert!(prefs.is_source_enabled("dnf"));
        assert!(prefs.is_source_enabled("flatpak"));
        assert!(prefs.is_source_enabled("firmware"));
        assert!(!prefs.is_source_enabled("distrobox"));
        assert!(!prefs.is_source_enabled("toolbx"));
    }

    #[test]
    fn config_path_prefers_xdg_then_falls_back_to_home() {
        assert_eq!(
            config_path_from(
                Some(OsStr::new("/tmp/xdg-cfg")),
                Some(OsStr::new("/home/alice"))
            ),
            Some(PathBuf::from("/tmp/xdg-cfg/fedora-updater/ui.json"))
        );
        assert_eq!(
            config_path_from(None, Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/fedora-updater/ui.json"))
        );
        assert_eq!(
            config_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/fedora-updater/ui.json"))
        );
        assert_eq!(
            config_path_from(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
        assert_eq!(config_path_from(None, None), None);
    }

    #[test]
    fn save_and_load_round_trip_creates_missing_parent_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/fedora-updater/ui.json");
        let mut prefs = UiPrefs {
            sidebar_open: false,
            window_width: 1120,
            window_height: 740,
            disabled_sources: BTreeSet::new(),
            enabled_opt_in_sources: BTreeSet::new(),
            custom_hooks: Vec::new(),
            ..Default::default()
        };
        prefs.set_source_enabled("firmware", false);
        prefs.set_source_enabled("toolbx", true);

        save_to(&path, &prefs).expect("save ui prefs");
        assert!(path.is_file());
        assert_eq!(load_from(&path), prefs);
        assert!(!load_from(&path).is_source_enabled("firmware"));
        assert!(load_from(&path).is_source_enabled("toolbx"));
        assert!(!load_from(&path).is_source_enabled("distrobox"));
    }

    #[test]
    fn load_recovers_cleanly_from_missing_empty_corrupt_or_invalid_dimensions() {
        let dir = tempfile::tempdir().expect("tempdir");

        let missing = dir.path().join("does-not-exist.json");
        assert_eq!(load_from(&missing), UiPrefs::default());

        let empty = dir.path().join("empty.json");
        fs::write(&empty, "").expect("write empty");
        assert_eq!(load_from(&empty), UiPrefs::default());

        let corrupt = dir.path().join("corrupt.json");
        fs::write(&corrupt, "{not valid json!!!").expect("write corrupt");
        assert_eq!(load_from(&corrupt), UiPrefs::default());

        let partial = dir.path().join("partial.json");
        fs::write(&partial, r#"{"sidebar_open": false}"#).expect("write partial");
        assert_eq!(
            load_from(&partial),
            UiPrefs {
                sidebar_open: false,
                window_width: DEFAULT_WINDOW_WIDTH,
                window_height: DEFAULT_WINDOW_HEIGHT,
                disabled_sources: BTreeSet::new(),
                enabled_opt_in_sources: BTreeSet::new(),
                custom_hooks: Vec::new(),
                ..Default::default()
            }
        );

        let undersized = dir.path().join("undersized.json");
        fs::write(
            &undersized,
            r#"{"sidebar_open": false, "window_width": 0, "window_height": -20}"#,
        )
        .expect("write undersized");
        assert_eq!(
            load_from(&undersized),
            UiPrefs {
                sidebar_open: false,
                window_width: DEFAULT_WINDOW_WIDTH,
                window_height: DEFAULT_WINDOW_HEIGHT,
                disabled_sources: BTreeSet::new(),
                enabled_opt_in_sources: BTreeSet::new(),
                custom_hooks: Vec::new(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn legacy_ui_json_without_disabled_sources_enables_all_sources_and_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy_path = dir.path().join("ui.json");
        fs::write(
            &legacy_path,
            r#"{
  "sidebar_open": false,
  "window_width": 1080,
  "window_height": 720
}
"#,
        )
        .expect("write legacy json");

        let mut loaded = load_from(&legacy_path);
        assert!(!loaded.sidebar_open);
        assert_eq!(loaded.window_width, 1080);
        assert_eq!(loaded.window_height, 720);
        assert!(loaded.disabled_sources.is_empty());
        assert!(loaded.enabled_opt_in_sources.is_empty());
        assert!(loaded.is_source_enabled("dnf"));
        assert!(loaded.is_source_enabled("flatpak"));
        assert!(loaded.is_source_enabled("firmware"));
        assert!(!loaded.is_source_enabled("distrobox"));
        assert!(!loaded.is_source_enabled("toolbx"));

        loaded.set_source_enabled("  Flatpak  ", false);
        loaded.set_source_enabled("dnf", false);
        loaded.set_source_enabled("dnf", true);
        loaded.set_source_enabled("  Distrobox ", true);
        loaded.set_source_enabled("   ", false);
        assert!(!loaded.is_source_enabled("flatpak"));
        assert!(loaded.is_source_enabled("dnf"));
        assert!(loaded.is_source_enabled("distrobox"));
        assert!(!loaded.is_source_enabled("toolbx"));

        save_to(&legacy_path, &loaded).expect("save updated prefs");
        let reloaded = load_from(&legacy_path);
        assert_eq!(
            reloaded.disabled_sources,
            BTreeSet::from(["flatpak".into()])
        );
        assert_eq!(
            reloaded.enabled_opt_in_sources,
            BTreeSet::from(["distrobox".into()])
        );
        assert!(!reloaded.is_source_enabled("FLATPAK"));
        assert!(reloaded.is_source_enabled("firmware"));
        assert!(reloaded.is_source_enabled("DISTROBOX"));
        assert!(!reloaded.is_source_enabled("TOOLBX"));
    }

    #[test]
    fn preview_or_screenshot_flags_bypass_disk_reads_and_writes() {
        assert!(!persistence_disabled_from(None, None));
        assert!(persistence_disabled_from(Some(OsStr::new("ready")), None));
        assert!(persistence_disabled_from(
            None,
            Some(OsStr::new("/tmp/out.png"))
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fedora-updater/ui.json");
        let custom = UiPrefs {
            sidebar_open: false,
            window_width: 1024,
            window_height: 700,
            disabled_sources: BTreeSet::from(["firmware".into()]),
            enabled_opt_in_sources: BTreeSet::from(["toolbx".into()]),
            custom_hooks: vec![CustomHook {
                name: "Cargo update".into(),
                check_command: Some("cargo install-update --list".into()),
                apply_command: "cargo install-update -a".into(),
                enabled: true,
            }],
            ..Default::default()
        };

        assert!(!save_if_enabled(Some(&path), &custom, true));
        assert!(
            !path.exists(),
            "disabled save must never create or write ui.json"
        );

        assert!(save_if_enabled(Some(&path), &custom, false));
        assert_eq!(load_if_enabled(Some(&path), false), custom);
        assert_eq!(
            load_if_enabled(Some(&path), true),
            UiPrefs::default(),
            "disabled load must return defaults rather than reading disk"
        );
        assert_eq!(load_if_enabled(None, false), UiPrefs::default());
        assert!(!save_if_enabled(None, &custom, false));
    }

    #[test]
    fn custom_hooks_persist_normalize_and_preserve_legacy_json_compatibility() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui.json");
        fs::write(
            &path,
            r#"{"sidebar_open":true,"window_width":1000,"window_height":700,"disabled_sources":["dnf"]}"#,
        )
        .expect("write legacy json");
        let mut loaded = load_from(&path);
        assert!(loaded.custom_hooks.is_empty());
        assert!(!loaded.source_config().is_enabled(UpdateSource::CustomHook));

        loaded.custom_hooks.push(CustomHook {
            name: "  Chezmoi  ".into(),
            check_command: Some("   ".into()),
            apply_command: "  chezmoi update  ".into(),
            enabled: true,
        });
        loaded.custom_hooks.push(CustomHook {
            name: "   ".into(),
            check_command: None,
            apply_command: "echo invalid".into(),
            enabled: true,
        });
        save_to(&path, &loaded).expect("save custom hooks");

        let reloaded = load_from(&path);
        assert_eq!(reloaded.custom_hooks.len(), 1);
        assert_eq!(reloaded.custom_hooks[0].name, "Chezmoi");
        assert_eq!(reloaded.custom_hooks[0].check_command, None);
        assert_eq!(reloaded.custom_hooks[0].apply_command, "chezmoi update");
        assert!(reloaded.custom_hooks[0].enabled);
        assert!(reloaded
            .source_config()
            .is_enabled(UpdateSource::CustomHook));
    }

    #[test]
    fn legacy_ui_json_with_stale_uv_and_pipx_keys_deserializes_and_prunes_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui.json");
        fs::write(
            &path,
            r#"{
  "sidebar_open": false,
  "window_width": 1100,
  "window_height": 760,
  "disabled_sources": ["uv", "uv-tools", "pipx", "firmware", "unknown-legacy"],
  "enabled_opt_in_sources": ["pipx", "toolbx"]
}
"#,
        )
        .expect("write legacy ui.json");

        let loaded = load_from(&path);
        assert!(!loaded.sidebar_open);
        assert_eq!(loaded.window_width, 1100);
        assert_eq!(loaded.window_height, 760);
        assert_eq!(loaded.disabled_sources, BTreeSet::from(["firmware".into()]));
        assert_eq!(
            loaded.enabled_opt_in_sources,
            BTreeSet::from(["toolbx".into()])
        );
        assert!(!loaded.is_source_enabled("firmware"));
        assert!(loaded.is_source_enabled("toolbx"));
        assert!(loaded.custom_hooks.is_empty());
        assert!(loaded.run_log_enabled);
        assert_eq!(loaded.log_retention_days, DEFAULT_LOG_RETENTION_DAYS);
        assert_eq!(loaded.log_preserve_before_ts, None);

        save_to(&path, &loaded).expect("save pruned prefs");
        let reloaded = load_from(&path);
        assert_eq!(reloaded, loaded);
    }

    #[test]
    fn run_log_preferences_persist_and_clamp_out_of_range_retention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui.json");
        let custom = UiPrefs {
            run_log_enabled: false,
            log_retention_days: 99_999,
            log_preserve_before_ts: Some(1_790_000_000),
            ..Default::default()
        };
        save_to(&path, &custom).expect("save run log prefs");
        let loaded = load_from(&path);
        assert!(!loaded.run_log_enabled);
        assert_eq!(
            loaded.log_retention_days,
            fedora_updater::run_log::MAX_LOG_RETENTION_DAYS
        );
        assert_eq!(loaded.log_preserve_before_ts, Some(1_790_000_000));
    }
}
