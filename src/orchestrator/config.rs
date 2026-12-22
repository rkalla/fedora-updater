//! Source configuration, opt-in filtering, and host binary availability probing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::backend::{brew, containers, hooks, mise, rpm_ostree, rustup};
use crate::model::UpdateSource;

fn normalize_config_keys(keys: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    keys.into_iter()
        .map(|key| key.trim().to_ascii_lowercase())
        .filter(|key| !key.is_empty() && UpdateSource::is_known_pref_key(key))
        .collect()
}

/// Enabled/disabled source filter applied during check and apply pipelines.
/// Opt-in sources (`Distrobox`, `Toolbx`) remain disabled unless explicitly enabled,
/// and `CustomHook` activates only when at least one enabled valid hook is configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceConfig {
    pub disabled_keys: BTreeSet<String>,
    pub enabled_opt_in_keys: BTreeSet<String>,
    pub custom_hooks: Vec<hooks::CustomHook>,
}

impl SourceConfig {
    pub fn all_enabled() -> Self {
        let enabled_opt_in_keys = UpdateSource::ALL
            .iter()
            .copied()
            .filter(|s| s.is_opt_in())
            .map(|s| s.pref_key().to_string())
            .collect();
        Self {
            disabled_keys: BTreeSet::new(),
            enabled_opt_in_keys,
            custom_hooks: Vec::new(),
        }
    }

    pub fn from_disabled_keys(keys: impl IntoIterator<Item = String>) -> Self {
        Self::from_prefs(keys, std::iter::empty())
    }

    pub fn from_prefs(
        disabled_keys: impl IntoIterator<Item = String>,
        enabled_opt_in_keys: impl IntoIterator<Item = String>,
    ) -> Self {
        Self::from_prefs_with_hooks(disabled_keys, enabled_opt_in_keys, Vec::new())
    }

    pub fn from_prefs_with_hooks(
        disabled_keys: impl IntoIterator<Item = String>,
        enabled_opt_in_keys: impl IntoIterator<Item = String>,
        custom_hooks: Vec<hooks::CustomHook>,
    ) -> Self {
        Self {
            disabled_keys: normalize_config_keys(disabled_keys),
            enabled_opt_in_keys: normalize_config_keys(enabled_opt_in_keys),
            custom_hooks: custom_hooks
                .into_iter()
                .map(|h| h.normalized())
                .filter(hooks::CustomHook::is_valid)
                .collect(),
        }
    }

    pub fn with_custom_hooks(mut self, custom_hooks: Vec<hooks::CustomHook>) -> Self {
        self.custom_hooks = custom_hooks
            .into_iter()
            .map(|h| h.normalized())
            .filter(hooks::CustomHook::is_valid)
            .collect();
        self
    }

    pub fn is_key_enabled(&self, pref_key: &str) -> bool {
        let normalized = pref_key.trim().to_ascii_lowercase();
        if UpdateSource::pref_key_is_opt_in(&normalized) {
            self.enabled_opt_in_keys.contains(&normalized)
                && !self.disabled_keys.contains(&normalized)
        } else {
            !self.disabled_keys.contains(&normalized)
        }
    }

    pub fn is_enabled(&self, source: UpdateSource) -> bool {
        if source == UpdateSource::CustomHook {
            return self.is_key_enabled(source.pref_key())
                && !hooks::enabled_hooks_with_ids(&self.custom_hooks).is_empty();
        }
        self.is_key_enabled(source.pref_key())
    }

    pub fn enabled_sources(&self) -> Vec<UpdateSource> {
        self.enabled_sources_for_host(false)
    }

    pub fn enabled_sources_for_host(&self, ostree_booted: bool) -> Vec<UpdateSource> {
        UpdateSource::ALL
            .iter()
            .copied()
            .filter(|s| s.is_applicable_for_host(ostree_booted) && self.is_enabled(*s))
            .collect()
    }

    pub fn all_disabled(&self) -> bool {
        self.all_disabled_for_host(false)
    }

    pub fn all_disabled_for_host(&self, ostree_booted: bool) -> bool {
        !UpdateSource::ALL
            .iter()
            .any(|s| s.is_applicable_for_host(ostree_booted) && self.is_enabled(*s))
    }

    pub fn disable(&mut self, pref_key: &str) {
        let normalized = pref_key.trim().to_ascii_lowercase();
        if normalized.is_empty() || !UpdateSource::is_known_pref_key(&normalized) {
            return;
        }
        if UpdateSource::pref_key_is_opt_in(&normalized) {
            self.enabled_opt_in_keys.remove(&normalized);
        } else {
            self.disabled_keys.insert(normalized);
        }
    }

    pub fn enable(&mut self, pref_key: &str) {
        let normalized = pref_key.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return;
        }
        self.disabled_keys.remove(&normalized);
        if UpdateSource::pref_key_is_opt_in(&normalized) {
            self.enabled_opt_in_keys.insert(normalized);
        }
    }
}

/// Detected host availability for a preference-level update source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAvailability {
    pub pref_key: &'static str,
    pub installed: bool,
    pub subtitle: String,
}

pub(super) fn command_exists(program: &str) -> bool {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if dir.join(program).is_file() {
                return true;
            }
        }
    }
    Path::new("/usr/bin").join(program).is_file()
}

/// Optional executable paths injected into [`probe_source_availability_for_host_with`]
/// for deterministic offline tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostBinaryPaths<'a> {
    pub brew_bin: Option<&'a Path>,
    pub rustup_bin: Option<&'a Path>,
    pub mise_bin: Option<&'a Path>,
    pub rpm_ostree_bin: Option<&'a Path>,
    pub distrobox_bin: Option<&'a Path>,
    pub toolbox_bin: Option<&'a Path>,
}

/// Probe host availability of supported update sources without spawning processes.
pub fn probe_source_availability(
    native_dnf: bool,
    native_fwupd: bool,
    gnome_ext_available: bool,
) -> BTreeMap<String, SourceAvailability> {
    probe_source_availability_for_host(false, native_dnf, native_fwupd, gnome_ext_available)
}

/// Probe host availability of update sources for the given host mode without spawning processes.
pub fn probe_source_availability_for_host(
    ostree_booted: bool,
    native_dnf: bool,
    native_fwupd: bool,
    gnome_ext_available: bool,
) -> BTreeMap<String, SourceAvailability> {
    let brew_bin = brew::find_brew_binary();
    let rustup_bin = rustup::find_rustup_binary();
    let mise_bin = mise::find_mise_binary();
    let distrobox_bin = containers::find_distrobox_binary();
    let toolbox_bin = containers::find_toolbox_binary();
    let rpm_ostree_bin = if ostree_booted {
        rpm_ostree::find_rpm_ostree_binary()
    } else {
        None
    };
    probe_source_availability_for_host_with(
        ostree_booted,
        native_dnf,
        native_fwupd,
        gnome_ext_available,
        HostBinaryPaths {
            brew_bin: brew_bin.as_deref(),
            rustup_bin: rustup_bin.as_deref(),
            mise_bin: mise_bin.as_deref(),
            rpm_ostree_bin: rpm_ostree_bin.as_deref(),
            distrobox_bin: distrobox_bin.as_deref(),
            toolbox_bin: toolbox_bin.as_deref(),
        },
    )
}

/// Injectable variant of [`probe_source_availability`] for deterministic offline tests.
pub fn probe_source_availability_with(
    native_dnf: bool,
    native_fwupd: bool,
    brew_bin: Option<&Path>,
    gnome_ext_available: bool,
) -> BTreeMap<String, SourceAvailability> {
    probe_source_availability_for_host_with(
        false,
        native_dnf,
        native_fwupd,
        gnome_ext_available,
        HostBinaryPaths {
            brew_bin,
            ..Default::default()
        },
    )
}

/// Host-mode-aware injectable variant of [`probe_source_availability`] for offline tests.
pub fn probe_source_availability_for_host_with(
    ostree_booted: bool,
    native_dnf: bool,
    native_fwupd: bool,
    gnome_ext_available: bool,
    paths: HostBinaryPaths<'_>,
) -> BTreeMap<String, SourceAvailability> {
    let mut map = BTreeMap::new();
    if ostree_booted {
        let ostree_installed = paths.rpm_ostree_bin.is_some();
        let ostree_sub = match paths.rpm_ostree_bin {
            Some(path) => format!("Installed ({})", path.display()),
            None => "Not installed".into(),
        };
        map.insert(
            "rpm-ostree".into(),
            SourceAvailability {
                pref_key: "rpm-ostree",
                installed: ostree_installed,
                subtitle: ostree_sub,
            },
        );
    } else {
        let dnf_cli = command_exists("dnf");
        let dnf_installed = native_dnf || dnf_cli;
        let dnf_sub = if native_dnf {
            "Installed (dnf5daemon D-Bus)"
        } else if dnf_cli {
            "Installed (CLI)"
        } else {
            "Not installed"
        };
        map.insert(
            "dnf".into(),
            SourceAvailability {
                pref_key: "dnf",
                installed: dnf_installed,
                subtitle: dnf_sub.into(),
            },
        );
    }

    let fp_installed = command_exists("flatpak");
    map.insert(
        "flatpak".into(),
        SourceAvailability {
            pref_key: "flatpak",
            installed: fp_installed,
            subtitle: if fp_installed {
                "Installed"
            } else {
                "Not installed"
            }
            .into(),
        },
    );

    map.insert(
        "gnome-extensions".into(),
        SourceAvailability {
            pref_key: "gnome-extensions",
            installed: gnome_ext_available,
            subtitle: if gnome_ext_available {
                "Available (session D-Bus)".into()
            } else {
                "Not available (requires GNOME Shell)".into()
            },
        },
    );

    for (key, bin) in [
        ("homebrew", paths.brew_bin),
        ("rustup", paths.rustup_bin),
        ("mise", paths.mise_bin),
    ] {
        let installed = bin.is_some();
        let subtitle = match bin {
            Some(path) => format!("Installed ({})", path.display()),
            None => "Not installed".into(),
        };
        map.insert(
            key.into(),
            SourceAvailability {
                pref_key: key,
                installed,
                subtitle,
            },
        );
    }

    for (key, bin) in [
        ("distrobox", paths.distrobox_bin),
        ("toolbx", paths.toolbox_bin),
    ] {
        let installed = bin.is_some();
        let subtitle = if installed {
            "Updates installed containers when enabled"
        } else {
            "Not installed"
        };
        map.insert(
            key.into(),
            SourceAvailability {
                pref_key: key,
                installed,
                subtitle: subtitle.into(),
            },
        );
    }

    let fw_cli = command_exists("fwupdmgr");
    let fw_installed = native_fwupd || fw_cli;
    let fw_sub = if native_fwupd {
        "Installed (fwupd D-Bus)"
    } else if fw_cli {
        "Installed (CLI)"
    } else {
        "Not installed"
    };
    map.insert(
        "firmware".into(),
        SourceAvailability {
            pref_key: "firmware",
            installed: fw_installed,
            subtitle: fw_sub.into(),
        },
    );

    map
}

/// Optimistic default availability used before live host probing or in offline tests.
pub fn default_source_availability() -> BTreeMap<String, SourceAvailability> {
    default_source_availability_for_host(false)
}

/// Host-mode-aware optimistic default availability before live host probing.
pub fn default_source_availability_for_host(
    ostree_booted: bool,
) -> BTreeMap<String, SourceAvailability> {
    let mut map = BTreeMap::new();
    for src in UpdateSource::pref_sources_for_host(ostree_booted) {
        let key = src.pref_key();
        let installed = src.installed_by_default_for_host(ostree_booted);
        map.insert(
            key.into(),
            SourceAvailability {
                pref_key: key,
                installed,
                subtitle: if installed {
                    "Installed".into()
                } else {
                    "Not installed".into()
                },
            },
        );
    }
    map
}
