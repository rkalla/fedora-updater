//! Reboot execution, post-update unused cleanup, auth/privilege gates, and history loading.

use std::collections::BTreeSet;
use std::thread;

use async_channel::Sender;

use crate::backend::{brew, cleanup, dnf_dbus, flatpak, rpm_ostree, NativeOutcome};
use crate::model::{ApplyMode, AuthPurpose, Package, RetryAction, UpdateSource};
use crate::privilege::{close_session, kill_recorded_local_command, session_is_alive};
use crate::state::Event as StateEvent;

use super::apply::{dnf_cli_fallback_allowed, fwupd_cli_fallback_allowed};
use super::{line, send, OrchestratorRuntime, SourceConfig, SystemRuntime, WorkCancel, WorkerMsg};

pub const REBOOT_FAILED_TITLE: &str = "Reboot failed";
pub const REBOOT_SPAWN_FAILED_TITLE: &str = "Could not run systemctl reboot";

/// Map `systemctl reboot` output into a Failed-page detail string.
pub fn reboot_failure_detail(log: &str, code: i32) -> String {
    let trimmed = log.trim();
    if trimmed.to_ascii_lowercase().contains("block inhibitor") {
        "A process is still blocking shutdown — often an update finishing. Try again in a few seconds.".into()
    } else if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        format!("systemctl reboot exited with {code}")
    }
}

pub(super) fn reboot_fail_event(title: &'static str, detail: String) -> StateEvent {
    StateEvent::Fail {
        title: title.into(),
        detail,
        retry: RetryAction::Reboot,
    }
}

pub fn run_systemctl_reboot(tx: Sender<WorkerMsg>) {
    run_systemctl_reboot_with(tx, SystemRuntime);
}

/// Spawn [`execute_systemctl_reboot`] on a background thread using a custom [`OrchestratorRuntime`].
pub fn run_systemctl_reboot_with<R: OrchestratorRuntime>(tx: Sender<WorkerMsg>, runtime: R) {
    thread::spawn(move || {
        execute_systemctl_reboot(&tx, &runtime);
    });
}

/// Synchronously run native `systemd-logind` reboot with inhibitor pre-flight,
/// falling back to `systemctl reboot` when D-Bus is unavailable.
pub fn execute_systemctl_reboot<R: OrchestratorRuntime>(tx: &Sender<WorkerMsg>, runtime: &R) {
    match runtime.reboot_via_logind(&mut |l| line(tx, "logind", l)) {
        NativeOutcome::Handled(Ok(())) => return,
        NativeOutcome::Handled(Err(detail)) => {
            send(
                tx,
                WorkerMsg::Event(reboot_fail_event(REBOOT_FAILED_TITLE, detail)),
            );
            return;
        }
        NativeOutcome::Unavailable(_) => {}
    }

    let mut log = String::new();
    match runtime.run_local("systemctl", &["reboot"], &mut |l| {
        if !log.is_empty() {
            log.push('\n');
        }
        log.push_str(&l);
        line(tx, "systemctl", l);
    }) {
        Ok(0) => {}
        Ok(code) => send(
            tx,
            WorkerMsg::Event(reboot_fail_event(
                REBOOT_FAILED_TITLE,
                reboot_failure_detail(&log, code),
            )),
        ),
        Err(e) => send(
            tx,
            WorkerMsg::Event(reboot_fail_event(REBOOT_SPAWN_FAILED_TITLE, e)),
        ),
    }
}

/// Summary of a user-confirmed post-update cleanup execution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupRunOutcome {
    pub removed_count: usize,
    pub reclaimed_bytes: u64,
    pub failed_steps: Vec<String>,
    pub cancelled: bool,
    pub remaining_plan: cleanup::CleanupPlan,
}

/// Probe unused Flatpak runtimes and Homebrew leaves without modifying system state.
pub fn discover_cleanup(
    config: &SourceConfig,
    cancel: Option<&WorkCancel>,
) -> Result<cleanup::CleanupPlan, String> {
    discover_cleanup_with(&SystemRuntime, config, cancel)
}

/// Testable read-only unused cleanup discovery over an injected [`OrchestratorRuntime`].
pub fn discover_cleanup_with<R: OrchestratorRuntime>(
    runtime: &R,
    config: &SourceConfig,
    cancel: Option<&WorkCancel>,
) -> Result<cleanup::CleanupPlan, String> {
    if cancel.is_some_and(WorkCancel::is_cancelled) {
        return Err("cancelled".into());
    }

    let mut plan = cleanup::CleanupPlan::default();

    if config.is_enabled(UpdateSource::FlatpakUser) {
        for user in [true, false] {
            if cancel.is_some_and(WorkCancel::is_cancelled) {
                return Err("cancelled".into());
            }
            let scope_label = if user {
                "User Flatpak"
            } else {
                "System Flatpak"
            };
            match runtime.query_flatpak_unused(user) {
                NativeOutcome::Handled(Ok(refs)) => {
                    plan.items
                        .extend(cleanup::cleanup_items_from_flatpak_refs(&refs, user));
                }
                NativeOutcome::Handled(Err(err)) => {
                    plan.warnings.push(format!("{scope_label} cleanup probe: {err}"));
                }
                NativeOutcome::Unavailable(_) => {
                    if runtime.has_flatpak_cli() {
                        let args = cleanup::flatpak_uninstall_unused_dry_run_args(user);
                        let mut out = String::new();
                        let res = runtime.run_cancellable_local_env(
                            "flatpak",
                            &args,
                            &[],
                            cancel,
                            &mut |l| {
                                out.push_str(&l);
                                out.push('\n');
                            },
                        );
                        if cancel.is_some_and(WorkCancel::is_cancelled) {
                            return Err("cancelled".into());
                        }
                        match res {
                            Ok(code) => {
                                let parsed = cleanup::parse_flatpak_unused_dry_run(&out, user);
                                if !parsed.is_empty() {
                                    plan.items.extend(parsed);
                                } else {
                                    let lower = out.to_ascii_lowercase();
                                    let unsupported = lower.contains("unknown option");
                                    let nothing = lower.contains("nothing unused");
                                    if code != 0 && code != 1 && !unsupported && !nothing {
                                        plan.warnings.push(format!(
                                            "{scope_label} cleanup probe exited with {code}"
                                        ));
                                    }
                                }
                            }
                            Err(err) => {
                                plan.warnings.push(format!("{scope_label} cleanup probe: {err}"));
                            }
                        }
                    }
                }
            }
        }
    }

    if config.is_enabled(UpdateSource::Homebrew) {
        if let Some(brew_bin) = runtime.brew_binary() {
            if cancel.is_some_and(WorkCancel::is_cancelled) {
                return Err("cancelled".into());
            }
            let brew_str = brew_bin.to_string_lossy();
            let mut out = String::new();
            let res = runtime.run_cancellable_local_env(
                brew_str.as_ref(),
                &["autoremove", "--dry-run"],
                brew::NONINTERACTIVE_NO_AUTO_UPDATE_ENV,
                cancel,
                &mut |l| {
                    out.push_str(&l);
                    out.push('\n');
                },
            );
            if cancel.is_some_and(WorkCancel::is_cancelled) {
                return Err("cancelled".into());
            }
            match res {
                Ok(code) => {
                    let parsed = cleanup::parse_brew_autoremove_dry_run(&out);
                    if !parsed.is_empty() {
                        plan.items.extend(parsed);
                    } else if code != 0 {
                        plan.warnings
                            .push(format!("Homebrew cleanup probe exited with {code}"));
                    }
                }
                Err(err) => {
                    plan.warnings.push(format!("Homebrew cleanup probe: {err}"));
                }
            }
        }
    }

    plan.normalize();
    Ok(plan)
}

/// Execute a user-confirmed cleanup plan on the host and refresh remaining reclaimable items.
pub fn run_cleanup(
    plan: &cleanup::CleanupPlan,
    config: &SourceConfig,
    cancel: Option<&WorkCancel>,
    tx: Option<&Sender<WorkerMsg>>,
) -> CleanupRunOutcome {
    run_cleanup_with(&SystemRuntime, plan, config, cancel, tx)
}

/// Testable user-confirmed cleanup runner over an injected [`OrchestratorRuntime`].
///
/// Cleanup commands execute strictly locally without `--helper` / `pkexec`.
pub fn run_cleanup_with<R: OrchestratorRuntime>(
    runtime: &R,
    plan: &cleanup::CleanupPlan,
    config: &SourceConfig,
    cancel: Option<&WorkCancel>,
    tx: Option<&Sender<WorkerMsg>>,
) -> CleanupRunOutcome {
    let emit = |tag: &str, text: String| {
        if let Some(sender) = tx {
            line(sender, tag, text);
        }
    };

    if plan.is_empty() {
        return CleanupRunOutcome::default();
    }
    if cancel.is_some_and(WorkCancel::is_cancelled) {
        return CleanupRunOutcome {
            cancelled: true,
            remaining_plan: plan.clone(),
            ..CleanupRunOutcome::default()
        };
    }

    let mut failed_steps = Vec::new();
    let mut cancelled = false;

    for (enabled, tag, label, user) in [
        (
            plan.has_flatpak_user(),
            cleanup::CleanupSource::FlatpakUser.console_tag(),
            cleanup::CleanupSource::FlatpakUser.label(),
            true,
        ),
        (
            plan.has_flatpak_system(),
            cleanup::CleanupSource::FlatpakSystem.console_tag(),
            cleanup::CleanupSource::FlatpakSystem.label(),
            false,
        ),
    ] {
        if !enabled {
            continue;
        }
        if cancel.is_some_and(WorkCancel::is_cancelled) {
            cancelled = true;
            break;
        }
        emit("orchestrator", format!("── Cleaning unused {label} ──"));
        let args = cleanup::flatpak_uninstall_unused_args(user);
        let res = runtime.run_cancellable_local_env(
            "flatpak",
            &args,
            &[],
            cancel,
            &mut |l| emit(tag, l),
        );
        if cancel.is_some_and(WorkCancel::is_cancelled) {
            cancelled = true;
            break;
        }
        match res {
            Ok(0) => {}
            Ok(code) => {
                let msg = format!("{label} exited with {code}");
                emit(tag, format!("error: {msg}"));
                failed_steps.push(msg);
            }
            Err(err) => {
                let msg = format!("{label}: {err}");
                emit(tag, format!("error: {msg}"));
                failed_steps.push(msg);
            }
        }
    }

    if !cancelled && plan.has_homebrew() {
        if cancel.is_some_and(WorkCancel::is_cancelled) {
            cancelled = true;
        } else if let Some(brew_bin) = runtime.brew_binary() {
            let tag = cleanup::CleanupSource::Homebrew.console_tag();
            emit("orchestrator", "── Cleaning unused Homebrew formulae ──".into());
            let brew_str = brew_bin.to_string_lossy();
            let res = runtime.run_cancellable_local_env(
                brew_str.as_ref(),
                &["autoremove"],
                brew::NONINTERACTIVE_NO_AUTO_UPDATE_ENV,
                cancel,
                &mut |l| emit(tag, l),
            );
            if cancel.is_some_and(WorkCancel::is_cancelled) {
                cancelled = true;
            } else {
                match res {
                    Ok(0) => {}
                    Ok(code) => {
                        let msg = format!("Homebrew exited with {code}");
                        emit(tag, format!("error: {msg}"));
                        failed_steps.push(msg);
                    }
                    Err(err) => {
                        let msg = format!("Homebrew: {err}");
                        emit(tag, format!("error: {msg}"));
                        failed_steps.push(msg);
                    }
                }
            }
        } else {
            failed_steps.push("Homebrew binary not found".into());
        }
    }

    let remaining_plan = if cancelled {
        plan.clone()
    } else {
        discover_cleanup_with(runtime, config, cancel).unwrap_or_default()
    };

    let remaining_keys: BTreeSet<(cleanup::CleanupSource, String)> = remaining_plan
        .items
        .iter()
        .map(|item| (item.source, item.id.clone()))
        .collect();
    let mut removed_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    for item in &plan.items {
        if !remaining_keys.contains(&(item.source, item.id.clone())) {
            removed_count += 1;
            if let Some(bytes) = item.size_bytes {
                reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
            }
        }
    }

    CleanupRunOutcome {
        removed_count,
        reclaimed_bytes,
        failed_steps,
        cancelled,
        remaining_plan,
    }
}

pub fn session_started_event(purpose: AuthPurpose) -> StateEvent {
    StateEvent::SessionReady { purpose }
}

/// Close elevated helper and terminate any active local or native Flatpak work.
/// Call when the app window is closing — not after individual Check/Apply flows,
/// so the user is not re-prompted mid-session.
pub fn release_privileges() {
    dnf_dbus::cancel_active_transaction();
    rpm_ostree::cancel_active_transaction();
    flatpak::cancel_active_transaction();
    kill_recorded_local_command();
    close_session();
}

/// Whether Check/Apply can skip the polkit wait UI (helper already elevated).
pub fn can_skip_auth_ui() -> bool {
    session_is_alive()
}

/// Whether Check can bypass the polkit helper wait screen (`dnf5daemon` is zero-password).
pub fn can_skip_check_auth_ui(native_dnf: bool) -> bool {
    native_dnf || session_is_alive()
}

/// Whether Check requires opening our `--helper` polkit session up front.
/// Atomic OSTree hosts check zero-password via `rpm-ostree` and never use `--helper`.
pub fn check_requires_helper_auth(ostree_booted: bool, native_dnf: bool, config: &SourceConfig) -> bool {
    !ostree_booted && config.is_enabled(UpdateSource::Dnf) && !can_skip_check_auth_ui(native_dnf)
}

/// Whether Apply can bypass the helper wait screen (`dnf5daemon` prompts directly via polkit).
pub fn can_skip_apply_auth_ui(native_dnf: bool) -> bool {
    native_dnf || session_is_alive()
}

/// Whether Apply can skip our `--helper` auth prompt screen for this batch.
/// Only CLI `dnf` (`!native_dnf`) or non-download CLI `fwupdmgr` (`!native_fwupd`) need `--helper`;
/// `rpm-ostree` talks to `rpm-ostreed` Polkit directly without `--helper`.
pub fn apply_skips_helper_auth_ui(
    packages: &[Package],
    mode: ApplyMode,
    native_dnf: bool,
    native_fwupd: bool,
) -> bool {
    apply_skips_helper_auth_ui_with_partial(
        packages,
        mode,
        native_dnf,
        native_fwupd,
        &BTreeSet::new(),
    )
}

/// Whether Apply can skip our `--helper` auth prompt screen for this batch,
/// respecting fail-closed selective/non-live CLI fallback guards.
pub fn apply_skips_helper_auth_ui_with_partial(
    packages: &[Package],
    mode: ApplyMode,
    native_dnf: bool,
    native_fwupd: bool,
    partial_sources: &BTreeSet<UpdateSource>,
) -> bool {
    if session_is_alive() {
        return true;
    }
    let needs_dnf_helper = !native_dnf
        && dnf_cli_fallback_allowed(mode, partial_sources)
        && packages.iter().any(|p| p.source == UpdateSource::Dnf);
    let needs_fw_helper = !native_fwupd
        && fwupd_cli_fallback_allowed(mode, partial_sources)
        && packages.iter().any(|p| p.source == UpdateSource::Firmware);
    !(needs_dnf_helper || needs_fw_helper)
}

/// Load merged chronological update history across `org.rpm.dnf.v0.History` and `fwupd`.
pub fn execute_load_history<R: OrchestratorRuntime>(
    runtime: &R,
    limit: i64,
) -> Vec<dnf_dbus::HistoryEntry> {
    let dnf_txns = match runtime.query_dnf_history(limit) {
        NativeOutcome::Handled(Ok(list)) => list,
        _ => Vec::new(),
    };
    let fwupd_entries = match runtime.query_fwupd_history() {
        NativeOutcome::Handled(Ok(list)) => list,
        _ => Vec::new(),
    };
    dnf_dbus::merge_history(&dnf_txns, &fwupd_entries)
}

/// Load merged update history using [`SystemRuntime`].
pub fn load_history_system(limit: i64) -> Vec<dnf_dbus::HistoryEntry> {
    execute_load_history(&SystemRuntime, limit)
}
