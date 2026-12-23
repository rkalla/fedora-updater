//! Multi-backend update discovery (Check) pipeline.

use std::path::Path;
use std::thread;
use std::time::Instant;

use async_channel::Sender;

use crate::backend::{
    brew, containers, dnf, fwupd, hooks, mise, rpm_ostree, rustup, NativeOutcome,
};
use crate::helper_protocol::HelperCommand;
use crate::model::{Package, RetryAction, UpdateSource};
use crate::run_log::{
    sanitize_note, DnfRunMeta, RunKind, RunLogEntry, SourceRunStatus, SourceRunSummary,
    RUN_LOG_SCHEMA_VERSION,
};
use crate::state::Event as StateEvent;

use super::apply::summarize_apply_failure;
use super::runtime::{accept_helper_line, map_session_start_err};
use super::{
    begin_background_work, brew_program, container_program, elapsed_ms, format_run_banner,
    path_program, rpm_ostree_program, system_time_to_unix, CancelCheck, OrchestratorRuntime,
    SourceConfig, SystemRuntime, WorkCancel, WorkChannel, WorkerMsg,
};

/// Full check pipeline. Reuses the shared helper session when already elevated
/// (no second password); otherwise starts it once via polkit.
pub fn run_check_all(tx: Sender<WorkerMsg>) {
    run_check_with_config(tx, SourceConfig::all_enabled());
}

/// Full check pipeline honoring disabled sources in `config`.
pub fn run_check_with_config(tx: Sender<WorkerMsg>, config: SourceConfig) {
    let gen = begin_background_work();
    thread::spawn(move || {
        execute_check_all_inner(&tx, &SystemRuntime, CancelCheck::GlobalGen(gen), &config);
    });
}

/// Spawn [`execute_check_all`] on a background thread using a custom [`OrchestratorRuntime`].
pub fn run_check_all_with<R: OrchestratorRuntime>(tx: Sender<WorkerMsg>, runtime: R) -> WorkCancel {
    run_check_all_with_config(tx, runtime, SourceConfig::all_enabled())
}

/// Spawn [`execute_check_all_with_config`] on a background thread using a custom [`OrchestratorRuntime`].
pub fn run_check_all_with_config<R: OrchestratorRuntime>(
    tx: Sender<WorkerMsg>,
    runtime: R,
    config: SourceConfig,
) -> WorkCancel {
    let cancel = WorkCancel::new();
    let worker_cancel = cancel.clone();
    thread::spawn(move || {
        execute_check_all_inner(&tx, &runtime, CancelCheck::Token(worker_cancel), &config);
    });
    cancel
}

/// Synchronously run the full check pipeline against `runtime`.
pub fn execute_check_all<R: OrchestratorRuntime>(
    tx: &Sender<WorkerMsg>,
    runtime: &R,
    cancel: &WorkCancel,
) {
    execute_check_all_with_config(tx, runtime, cancel, &SourceConfig::all_enabled());
}

/// Synchronously run the check pipeline against `runtime`, skipping sources disabled in `config`.
pub fn execute_check_all_with_config<R: OrchestratorRuntime>(
    tx: &Sender<WorkerMsg>,
    runtime: &R,
    cancel: &WorkCancel,
    config: &SourceConfig,
) {
    execute_check_all_inner(tx, runtime, CancelCheck::Token(cancel.clone()), config);
}

fn summarize_check_source(
    source: UpdateSource,
    backend: &str,
    result: &Result<Vec<Package>, String>,
    duration_ms: u64,
    retried: bool,
    fallback: bool,
    dnf: Option<DnfRunMeta>,
) -> SourceRunSummary {
    match result {
        Ok(pkgs) => SourceRunSummary {
            source: source.console_tag().to_string(),
            backend: backend.to_string(),
            status: SourceRunStatus::Ok,
            duration_ms,
            items: pkgs.len(),
            security: crate::model::count_security(pkgs),
            bytes: pkgs.iter().filter_map(|p| p.size_bytes).sum(),
            retried,
            fallback,
            dnf,
            note: None,
        },
        Err(err) => SourceRunSummary {
            source: source.console_tag().to_string(),
            backend: backend.to_string(),
            status: SourceRunStatus::Error,
            duration_ms,
            items: 0,
            security: 0,
            bytes: 0,
            retried,
            fallback,
            dnf,
            note: if source == UpdateSource::CustomHook {
                Some("custom hook check failed".into())
            } else {
                sanitize_note(err)
            },
        },
    }
}

pub(super) fn execute_check_all_inner<R: OrchestratorRuntime>(
    tx: &Sender<WorkerMsg>,
    runtime: &R,
    cancel: CancelCheck,
    config: &SourceConfig,
) {
    let run_started = Instant::now();
    let ch = WorkChannel { tx, cancel };
    let ostree_booted = runtime.is_ostree_booted();
    if config.all_disabled_for_host(ostree_booted) {
        ch.event(StateEvent::Fail {
            title: "All update sources are disabled".into(),
            detail:
                "Enable at least one update source in Preferences (Ctrl+,) to check for updates."
                    .into(),
            retry: RetryAction::CheckAgain,
        });
        return;
    }

    let dnf_enabled = !ostree_booted && config.is_enabled(UpdateSource::Dnf);
    let ostree_enabled = ostree_booted && config.is_enabled(UpdateSource::RpmOstree);
    // Use zero-password dnf5daemon SessionManager.open_session({}) when available;
    // only elevate the helper session up front when falling back to CLI DNF.
    let use_native_dnf = dnf_enabled && runtime.dnf_dbus_available();
    let mut session_ensured = false;
    if dnf_enabled && !use_native_dnf {
        eprintln!("[fedora-updater] dnf5daemon D-Bus unavailable for check; falling back to dnf CLI helper");
        let started = runtime.ensure_session();
        if !ch.is_current() {
            return;
        }
        if let Err(e) = started {
            map_session_start_err(&ch, e, RetryAction::CheckAgain);
            return;
        }
        session_ensured = true;
    }
    ch.send(WorkerMsg::SessionStarted);
    ch.line("orchestrator", format_run_banner("Checking for updates"));

    let mut all = Vec::new();
    let mut soft_errors = Vec::new();
    let mut source_runs: Vec<SourceRunSummary> = Vec::new();

    if !ch.is_current() {
        return;
    }

    // 1) System engine: rpm-ostree (zero-password) on Atomic hosts, DNF on classic hosts.
    if ostree_enabled {
        let t0 = Instant::now();
        let ostree_res = run_rpm_ostree_check(&ch, runtime);
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::RpmOstree,
            "rpm-ostree",
            &ostree_res,
            elapsed_ms(t0),
            false,
            false,
            None,
        ));
        emit_backend_check(
            &ch,
            UpdateSource::RpmOstree,
            ostree_res,
            &mut all,
            &mut soft_errors,
        );
    } else if dnf_enabled {
        let t0 = Instant::now();
        let mut dnf_backend = "dnf5daemon";
        let mut dnf_fallback = false;
        let mut dnf_retried = false;
        let mut dnf_meta: Option<DnfRunMeta> = None;

        let dnf_res = if use_native_dnf {
            match runtime.check_dnf_dbus_with_report(&mut |l| ch.line("dnf", l)) {
                NativeOutcome::Handled(Ok(report)) => {
                    dnf_meta = report.meta;
                    dnf_retried = report.retried;
                    Ok(report.packages)
                }
                NativeOutcome::Handled(Err(e)) => Err(e),
                NativeOutcome::Unavailable(reason) => {
                    dnf_backend = "dnf-cli";
                    dnf_fallback = true;
                    eprintln!("[fedora-updater] dnf5daemon check unavailable ({reason}); falling back to dnf CLI helper");
                    if !session_ensured {
                        match runtime.ensure_session() {
                            Ok(()) => session_ensured = true,
                            Err(e) => {
                                return map_session_start_err(&ch, e, RetryAction::CheckAgain)
                            }
                        }
                    }
                    if !ch.is_current() {
                        return;
                    }
                    run_helper_check(&ch, runtime, HelperCommand::CheckDnf, "dnf", |log, code| {
                        let mut pkgs = dnf::parse_check_update(log);
                        if dnf::check_exit_is_hard_error(code, &pkgs) {
                            Err(format!("dnf check-update failed (exit {code})"))
                        } else {
                            attach_dnf_download_sizes(&ch, runtime, &mut pkgs);
                            Ok(pkgs)
                        }
                    })
                }
            }
        } else {
            dnf_backend = "dnf-cli";
            dnf_fallback = true;
            run_helper_check(&ch, runtime, HelperCommand::CheckDnf, "dnf", |log, code| {
                let mut pkgs = dnf::parse_check_update(log);
                if dnf::check_exit_is_hard_error(code, &pkgs) {
                    Err(format!("dnf check-update failed (exit {code})"))
                } else {
                    attach_dnf_download_sizes(&ch, runtime, &mut pkgs);
                    Ok(pkgs)
                }
            })
        };
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::Dnf,
            dnf_backend,
            &dnf_res,
            elapsed_ms(t0),
            dnf_retried,
            dnf_fallback,
            dnf_meta,
        ));
        emit_backend_check(&ch, UpdateSource::Dnf, dnf_res, &mut all, &mut soft_errors);
    }

    // 2) Flatpak appstream (unprivileged). Names and versions come from this
    // metadata; the update set itself comes from libflatpak below.
    let fp_user_enabled = config.is_enabled(UpdateSource::FlatpakUser);
    let fp_sys_enabled = config.is_enabled(UpdateSource::FlatpakSystem);
    let mut fp_user_appstream_ms = 0u64;
    let mut fp_sys_appstream_ms = 0u64;
    if fp_user_enabled {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let _ = runtime.run_cancellable_local(
            "flatpak",
            &["update", "--user", "--appstream", "--noninteractive"],
            &mut |l| ch.line("flatpak-user", l),
        );
        fp_user_appstream_ms = elapsed_ms(t0);
    }
    if fp_sys_enabled {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let _ = runtime.run_cancellable_local(
            "flatpak",
            &["update", "--system", "--appstream", "--noninteractive"],
            &mut |l| ch.line("flatpak-system", l),
        );
        fp_sys_appstream_ms = elapsed_ms(t0);
    }

    // 3–4) Flatpak lists. Same decision as GNOME Software: a ref is included
    // when its commit changed or a related extension still needs installing.
    if fp_user_enabled {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let flatpak_user_res =
            run_flatpak_check(&ch, runtime, true).map_err(|e| format!("flatpak user: {e}"));
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::FlatpakUser,
            "libflatpak",
            &flatpak_user_res,
            fp_user_appstream_ms.saturating_add(elapsed_ms(t0)),
            false,
            false,
            None,
        ));
        emit_backend_check(
            &ch,
            UpdateSource::FlatpakUser,
            flatpak_user_res,
            &mut all,
            &mut soft_errors,
        );
    }
    if fp_sys_enabled {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let flatpak_system_res =
            run_flatpak_check(&ch, runtime, false).map_err(|e| format!("flatpak system: {e}"));
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::FlatpakSystem,
            "libflatpak",
            &flatpak_system_res,
            fp_sys_appstream_ms.saturating_add(elapsed_ms(t0)),
            false,
            false,
            None,
        ));
        emit_backend_check(
            &ch,
            UpdateSource::FlatpakSystem,
            flatpak_system_res,
            &mut all,
            &mut soft_errors,
        );
    }

    // 4) GNOME Shell Extensions — unprivileged session D-Bus check when active and enabled.
    if config.is_enabled(UpdateSource::GnomeExtensions) && runtime.gnome_extensions_available() {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        if let NativeOutcome::Handled(ext_res) =
            runtime.check_gnome_extensions(&mut |l| ch.line("gnome-ext", l))
        {
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::GnomeExtensions,
                "gnome-shell-dbus",
                &ext_res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(
                &ch,
                UpdateSource::GnomeExtensions,
                ext_res,
                &mut all,
                &mut soft_errors,
            );
        }
    }

    // 5) Homebrew — unprivileged user-space check when detected and enabled.
    if config.is_enabled(UpdateSource::Homebrew) {
        if let Some(brew_bin) = brew_program(runtime) {
            if !ch.is_current() {
                return;
            }
            let t0 = Instant::now();
            let brew_res = run_brew_check(&ch, runtime, &brew_bin, &mut soft_errors);
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::Homebrew,
                "brew",
                &brew_res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(
                &ch,
                UpdateSource::Homebrew,
                brew_res,
                &mut all,
                &mut soft_errors,
            );
        }
    }

    // 5b) User-space developer toolchains (rustup, mise) — silent when absent.
    if config.is_enabled(UpdateSource::Rustup) {
        if let Some(bin) = path_program(runtime.rustup_binary()) {
            let t0 = Instant::now();
            let res = run_rustup_check(&ch, runtime, &bin);
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::Rustup,
                "rustup",
                &res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(&ch, UpdateSource::Rustup, res, &mut all, &mut soft_errors);
        }
    }
    if config.is_enabled(UpdateSource::Mise) {
        if let Some(bin) = path_program(runtime.mise_binary()) {
            let t0 = Instant::now();
            let res = run_mise_check(&ch, runtime, &bin);
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::Mise,
                "mise",
                &res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(&ch, UpdateSource::Mise, res, &mut all, &mut soft_errors);
        }
    }

    // 6) Distrobox & Toolbx — unprivileged rootless container discovery when opted-in and installed.
    let mut discovered_distrobox: Vec<containers::ContainerInfo> = Vec::new();
    if config.is_enabled(UpdateSource::Distrobox) {
        if let Some(dbox_bin) = container_program(runtime, UpdateSource::Distrobox) {
            if !ch.is_current() {
                return;
            }
            let t0 = Instant::now();
            let dbox_res = match run_container_list_check(
                &ch,
                runtime,
                UpdateSource::Distrobox,
                &dbox_bin,
                &[],
            ) {
                Ok((pkgs, infos)) => {
                    discovered_distrobox = infos;
                    Ok(pkgs)
                }
                Err(err) => Err(err),
            };
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::Distrobox,
                "distrobox",
                &dbox_res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(
                &ch,
                UpdateSource::Distrobox,
                dbox_res,
                &mut all,
                &mut soft_errors,
            );
        }
    }
    if config.is_enabled(UpdateSource::Toolbx) {
        if let Some(tbx_bin) = container_program(runtime, UpdateSource::Toolbx) {
            if !ch.is_current() {
                return;
            }
            let t0 = Instant::now();
            let tbx_res = run_container_list_check(
                &ch,
                runtime,
                UpdateSource::Toolbx,
                &tbx_bin,
                &discovered_distrobox,
            )
            .map(|(pkgs, _)| pkgs);
            if !ch.is_current() {
                return;
            }
            source_runs.push(summarize_check_source(
                UpdateSource::Toolbx,
                "toolbox",
                &tbx_res,
                elapsed_ms(t0),
                false,
                false,
                None,
            ));
            emit_backend_check(
                &ch,
                UpdateSource::Toolbx,
                tbx_res,
                &mut all,
                &mut soft_errors,
            );
        }
    }

    if config.is_enabled(UpdateSource::CustomHook) {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let hooks_res = check_custom_hooks(&ch, runtime, &config.custom_hooks, &mut soft_errors);
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::CustomHook,
            "custom-hook",
            &hooks_res,
            elapsed_ms(t0),
            false,
            false,
            None,
        ));
        emit_backend_check(
            &ch,
            UpdateSource::CustomHook,
            hooks_res,
            &mut all,
            &mut soft_errors,
        );
    }

    // 5) fwupd — prefer native org.freedesktop.fwupd D-Bus, falling back cleanly
    // to the Phase 1 privileged fwupdmgr CLI helper when unavailable.
    if config.is_enabled(UpdateSource::Firmware) {
        if !ch.is_current() {
            return;
        }
        let t0 = Instant::now();
        let mut fw_backend = "fwupd-dbus";
        let mut fw_fallback = false;
        let fwupd_res = match runtime.check_fwupd_dbus(&mut |l| ch.line("fwupd", l)) {
            NativeOutcome::Handled(res) => res,
            NativeOutcome::Unavailable(reason) => {
                fw_backend = "fwupd-cli";
                fw_fallback = true;
                eprintln!("[fedora-updater] fwupd D-Bus check unavailable ({reason}); falling back to fwupdmgr CLI helper");
                let ready = if session_ensured {
                    Ok(())
                } else {
                    match runtime.ensure_session() {
                        Ok(()) => {
                            session_ensured = true;
                            Ok(())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                };
                match ready {
                    Ok(()) => {
                        if !ch.is_current() {
                            return;
                        }
                        let _ = run_helper_check(
                            &ch,
                            runtime,
                            HelperCommand::CheckFwupdRefresh,
                            "fwupd",
                            |_log, _code| Ok(Vec::new()),
                        );
                        if !ch.is_current() {
                            return;
                        }

                        run_helper_check(
                            &ch,
                            runtime,
                            HelperCommand::CheckFwupd,
                            "fwupd",
                            |log, code| {
                                let pkgs = fwupd::parse_get_updates(log);
                                if code != 0 && pkgs.is_empty() {
                                    let lower = log.to_ascii_lowercase();
                                    if lower.contains("not found") || lower.contains("no such file")
                                    {
                                        return Err("fwupd not available".into());
                                    }
                                    if fwupd::check_output_is_no_updates(log, code) {
                                        return Ok(vec![]);
                                    }
                                    return Err(format!("fwupdmgr get-updates exit {code}"));
                                }
                                Ok(pkgs)
                            },
                        )
                    }
                    Err(err) => Err(err),
                }
            }
        };
        if !ch.is_current() {
            return;
        }
        source_runs.push(summarize_check_source(
            UpdateSource::Firmware,
            fw_backend,
            &fwupd_res,
            elapsed_ms(t0),
            false,
            fw_fallback,
            None,
        ));
        emit_backend_check(
            &ch,
            UpdateSource::Firmware,
            fwupd_res,
            &mut all,
            &mut soft_errors,
        );
    }
    let _ = session_ensured;

    if !ch.is_current() {
        return;
    }

    let finished_at = runtime.now();
    ch.send(WorkerMsg::RunLogRecorded(RunLogEntry {
        v: RUN_LOG_SCHEMA_VERSION,
        ts: system_time_to_unix(finished_at),
        app_version: crate::APP_VERSION.to_string(),
        kind: RunKind::Check,
        duration_ms: elapsed_ms(run_started),
        apply_mode: None,
        sources: source_runs,
        needs_reboot: false,
    }));

    // Leave session open for Apply and later Checks (app-lifetime elevation).
    ch.event(StateEvent::CheckComplete {
        packages: all,
        soft_errors,
        listed_at: finished_at,
    });
}

fn emit_backend_check(
    ch: &WorkChannel,
    source: UpdateSource,
    result: Result<Vec<Package>, String>,
    all: &mut Vec<Package>,
    soft_errors: &mut Vec<String>,
) {
    if !ch.is_current() {
        return;
    }
    match result {
        Ok(pkgs) => {
            ch.event(StateEvent::BackendCheckDone {
                source,
                packages: pkgs.clone(),
                soft_error: None,
            });
            all.extend(pkgs);
        }
        Err(e) => {
            ch.event(StateEvent::BackendCheckDone {
                source,
                packages: Vec::new(),
                soft_error: Some(e.clone()),
            });
            soft_errors.push(e);
        }
    }
}

fn attach_dnf_download_sizes<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    pkgs: &mut [Package],
) {
    if pkgs.is_empty() || !ch.is_current() {
        return;
    }
    let mut log = String::new();
    match runtime.run_cancellable_local("dnf", dnf::REPOQUERY_UPGRADES_ARGS, &mut |l| {
        log.push_str(&l);
        log.push('\n');
    }) {
        Ok(_) => {
            let sizes = dnf::parse_repoquery_sizes(&log);
            let n = dnf::apply_download_sizes(pkgs, &sizes);
            if n > 0 {
                ch.line("dnf", format!("Download sizes for {n} package(s)"));
            }
        }
        Err(e) => {
            ch.line("dnf", format!("Could not query download sizes: {e}"));
        }
    }
}

fn run_helper_check<R, F>(
    ch: &WorkChannel,
    runtime: &R,
    cmd: HelperCommand,
    tag: &str,
    parse: F,
) -> Result<Vec<Package>, String>
where
    R: OrchestratorRuntime,
    F: Fn(&str, i32) -> Result<Vec<Package>, String>,
{
    let mut log = String::new();
    let code = runtime
        .run_helper(cmd, &mut |l| {
            accept_helper_line(ch, tag, &mut log, &l);
        })
        .map_err(|e| e.to_string())?;
    if !ch.is_current() {
        return Err("cancelled".into());
    }
    parse(&log, code)
}

fn run_flatpak_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    user: bool,
) -> Result<Vec<Package>, String> {
    let tag = if user {
        "flatpak-user"
    } else {
        "flatpak-system"
    };
    let scope = if user { "user" } else { "system" };
    let check = runtime.query_flatpak(user)?;
    if let Some(warning) = check.warning {
        ch.line(tag, warning);
    }
    ch.line(tag, format!("{} update(s) ({scope})", check.packages.len()));
    for package in &check.packages {
        if let Some((_, installs)) = package.detail.split_once("installs ") {
            ch.line(tag, format!("{} installs {installs}", package.name));
        }
    }
    Ok(check.packages)
}

fn run_rpm_ostree_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
) -> Result<Vec<Package>, String> {
    let bin = rpm_ostree_program(runtime)
        .ok_or_else(|| "rpm-ostree: executable not found".to_string())?;

    let status = match runtime.query_rpm_ostree_status() {
        NativeOutcome::Handled(Ok(st)) => {
            if let Some(booted) = st.booted_deployment() {
                let ver = booted
                    .version
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                ch.line(
                    "rpm-ostree",
                    format!("Booted deployment: {} ({ver})", booted.repo_label()),
                );
            }
            Some(st)
        }
        NativeOutcome::Handled(Err(e)) => {
            ch.line("rpm-ostree", format!("Status query skipped: {e}"));
            None
        }
        NativeOutcome::Unavailable(_) => None,
    };

    if !ch.is_current() {
        return Err("cancelled".into());
    }

    let work_cancel = ch.cancel.work_cancel();
    let mut check_log = String::new();
    let code = runtime
        .run_cancellable_local_env(
            &bin,
            &["upgrade", "--check"],
            rpm_ostree::NONINTERACTIVE_ENV,
            Some(&work_cancel),
            &mut |l| {
                if !l.trim().is_empty() {
                    ch.line("rpm-ostree", l.clone());
                }
                check_log.push_str(&l);
                check_log.push('\n');
            },
        )
        .map_err(|e| format!("rpm-ostree: {e}"))?;

    if !ch.is_current() {
        return Err("cancelled".into());
    }

    if rpm_ostree::check_exit_is_no_updates(code, &check_log) {
        ch.line("rpm-ostree", "No upgrade available.".into());
        return Ok(Vec::new());
    }

    let pkgs = match rpm_ostree::parse_upgrade_check(&check_log, status.as_ref()) {
        Ok(pkgs) => pkgs,
        Err(err) => {
            return Err(if code != 0 {
                summarize_apply_failure(UpdateSource::RpmOstree, &check_log, code)
            } else {
                format!("rpm-ostree: {err}")
            });
        }
    };

    if rpm_ostree::check_exit_is_hard_error(code, &check_log, &pkgs) {
        return Err(summarize_apply_failure(
            UpdateSource::RpmOstree,
            &check_log,
            code,
        ));
    }

    ch.line(
        "rpm-ostree",
        format!("{} update(s) in pending deployment", pkgs.len()),
    );
    Ok(pkgs)
}

fn run_container_list_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    source: UpdateSource,
    bin: &str,
    existing_distrobox: &[containers::ContainerInfo],
) -> Result<(Vec<Package>, Vec<containers::ContainerInfo>), String> {
    let tag = source.console_tag();
    let (args, label) = match source {
        UpdateSource::Distrobox => (&["list", "--no-color"][..], "Distrobox"),
        UpdateSource::Toolbx => (&["list", "--containers"][..], "Toolbx"),
        _ => return Ok((Vec::new(), Vec::new())),
    };
    let work_cancel = ch.cancel.work_cancel();
    let mut log = String::new();
    let code = runtime
        .run_cancellable_local_env(
            bin,
            args,
            containers::NONINTERACTIVE_ENV,
            Some(&work_cancel),
            &mut |l| {
                log.push_str(&l);
                log.push('\n');
            },
        )
        .map_err(|e| format!("{tag}: {e}"))?;

    if !ch.is_current() || work_cancel.is_cancelled() {
        return Err("cancelled".into());
    }

    let infos = match source {
        UpdateSource::Distrobox => containers::parse_distrobox_list(&log),
        UpdateSource::Toolbx => {
            let parsed = containers::parse_toolbox_list(&log);
            containers::filter_toolbox_duplicates(parsed, existing_distrobox)
        }
        _ => Vec::new(),
    };

    if infos.is_empty() && !containers::list_exit_is_empty(code, &log) {
        for line in log.lines().map(str::trim).filter(|l| !l.is_empty()).take(8) {
            ch.line(tag, line.to_string());
        }
        return Err(format!(
            "{tag}: {} list exited with {code}",
            label.to_ascii_lowercase()
        ));
    }

    if !infos.is_empty() {
        ch.line(tag, format!("{} {} container(s)", infos.len(), label));
        for info in &infos {
            ch.line(
                tag,
                format!("  {} ({} · {})", info.name, info.image, info.status),
            );
        }
    }

    let pkgs = infos
        .iter()
        .cloned()
        .map(|info| info.into_package(source))
        .collect();
    Ok((pkgs, infos))
}

fn run_brew_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    brew_bin: &str,
    soft_errors: &mut Vec<String>,
) -> Result<Vec<Package>, String> {
    let work_cancel = ch.cancel.work_cancel();
    let mut refresh_log = String::new();
    let refresh_warning = match runtime.run_cancellable_local_env(
        brew_bin,
        &["update", "--quiet"],
        brew::CHECK_REFRESH_ENV,
        Some(&work_cancel),
        &mut |l| {
            if !l.trim().is_empty() {
                ch.line("brew", l.clone());
            }
            refresh_log.push_str(&l);
            refresh_log.push('\n');
        },
    ) {
        Ok(0) => None,
        Ok(code) => {
            let detail = summarize_apply_failure(UpdateSource::Homebrew, &refresh_log, code);
            ch.line("brew", format!("Tap refresh warning: {detail}"));
            Some(format!("Homebrew tap refresh failed (exit {code})"))
        }
        Err(err) => {
            if !ch.is_current() {
                return Err("cancelled".into());
            }
            ch.line("brew", format!("Tap refresh warning: {err}"));
            Some(format!("Homebrew tap refresh failed: {err}"))
        }
    };

    if !ch.is_current() {
        return Err("cancelled".into());
    }

    let mut json_log = String::new();
    let code = runtime
        .run_cancellable_local_env(
            brew_bin,
            &["outdated", "--json=v2"],
            brew::NONINTERACTIVE_NO_AUTO_UPDATE_ENV,
            Some(&work_cancel),
            &mut |l| {
                json_log.push_str(&l);
                json_log.push('\n');
            },
        )
        .map_err(|e| format!("homebrew: {e}"))?;

    if !ch.is_current() {
        return Err("cancelled".into());
    }

    if code != 0 {
        for line in json_log.lines().map(str::trim).filter(|l| !l.is_empty()) {
            ch.line("brew", line.to_string());
        }
        return Err(format!("homebrew: brew outdated exited with {code}"));
    }

    match brew::parse_outdated_json(&json_log) {
        Ok(pkgs) => {
            ch.line("brew", format!("{} update(s) (brew)", pkgs.len()));
            for pkg in &pkgs {
                let ver = match pkg.old_version.as_deref() {
                    Some(old) => format!("{old} → {}", pkg.version),
                    None => pkg.version.clone(),
                };
                ch.line("brew", format!("  {} ({ver})", pkg.name));
            }
            if let Some(warn) = refresh_warning {
                soft_errors.push(warn);
            }
            Ok(pkgs)
        }
        Err(err) => {
            for line in json_log
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(8)
            {
                ch.line("brew", line.to_string());
            }
            Err(format!("homebrew: {err}"))
        }
    }
}

fn log_truncated_lines(ch: &WorkChannel, tag: &str, log: &str) {
    for line in log.lines().map(str::trim).filter(|l| !l.is_empty()).take(8) {
        ch.line(tag, line.to_string());
    }
}

fn log_discovered_toolchain_packages(ch: &WorkChannel, tag: &str, pkgs: &[Package]) {
    ch.line(tag, format!("{} update(s) ({tag})", pkgs.len()));
    for pkg in pkgs {
        ch.line(tag, format!("  {} ({})", pkg.name, pkg.version_line()));
    }
}

fn run_capture_local<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    bin: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    work_cancel: &WorkCancel,
    tag: &str,
) -> Result<(i32, String), String> {
    let mut log = String::new();
    let code = runtime
        .run_cancellable_local_env(bin, args, envs, Some(work_cancel), &mut |l| {
            log.push_str(&l);
            log.push('\n');
        })
        .map_err(|e| format!("{tag}: {e}"))?;
    if !ch.is_current() || work_cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    Ok((code, log))
}

fn run_rustup_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    rustup_bin: &str,
) -> Result<Vec<Package>, String> {
    let work_cancel = ch.cancel.work_cancel();
    let (code, log) = run_capture_local(
        ch,
        runtime,
        rustup_bin,
        &["check"],
        &[],
        &work_cancel,
        "rustup",
    )?;
    if !rustup::check_exit_is_ok(code) {
        log_truncated_lines(ch, "rustup", &log);
        return Err(format!("rustup: rustup check exited with {code}"));
    }
    let pkgs = rustup::parse_rustup_check_for_binary(&log, Some(Path::new(rustup_bin)));
    log_discovered_toolchain_packages(ch, "rustup", &pkgs);
    Ok(pkgs)
}

fn run_mise_check<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    mise_bin: &str,
) -> Result<Vec<Package>, String> {
    let work_cancel = ch.cancel.work_cancel();
    let (code, json_log) = run_capture_local(
        ch,
        runtime,
        mise_bin,
        &["outdated", "--json"],
        mise::CHECK_ENV,
        &work_cancel,
        "mise",
    )?;
    if code != 0 {
        log_truncated_lines(ch, "mise", &json_log);
        return Err(format!("mise: mise outdated exited with {code}"));
    }
    match mise::parse_mise_outdated_json(&json_log) {
        Ok(pkgs) => {
            log_discovered_toolchain_packages(ch, "mise", &pkgs);
            Ok(pkgs)
        }
        Err(err) => {
            log_truncated_lines(ch, "mise", &json_log);
            Err(format!("mise: {err}"))
        }
    }
}

fn check_custom_hooks<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    custom_hooks: &[hooks::CustomHook],
    soft_errors: &mut Vec<String>,
) -> Result<Vec<Package>, String> {
    let tag = UpdateSource::CustomHook.console_tag();
    let work_cancel = ch.cancel.work_cancel();
    let active = hooks::enabled_hooks_with_ids(custom_hooks);
    if active.is_empty() {
        return Ok(Vec::new());
    }

    let mut pkgs = Vec::new();
    let mut hook_errors = Vec::new();

    for (id, hook) in active {
        if !ch.is_current() || work_cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        if let Some(check_cmd) = hook.check_command.as_deref() {
            ch.line(tag, format!("Checking custom hook \"{}\"…", hook.name));
            let mut out = String::new();
            let exec_res = runtime.run_cancellable_local_env(
                "sh",
                &["-c", check_cmd],
                &[],
                Some(&work_cancel),
                &mut |l| {
                    out.push_str(&l);
                    out.push('\n');
                },
            );
            if !ch.is_current() || work_cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            match exec_res {
                Ok(code) => {
                    let decision = hooks::interpret_check_result(code, &out);
                    match &decision {
                        hooks::HookCheckResult::UpToDate => {
                            ch.line(tag, format!("  {}: up to date", hook.name));
                        }
                        hooks::HookCheckResult::UpdateAvailable { summary, .. } => {
                            ch.line(tag, format!("  {}: {}", hook.name, summary));
                            if let Some(pkg) =
                                hooks::package_from_checked_hook(&id, &hook, &decision)
                            {
                                pkgs.push(pkg);
                            }
                        }
                        hooks::HookCheckResult::Failed(detail) => {
                            let msg = format!("{}: {detail}", hook.name);
                            ch.line(tag, format!("  error: {msg}"));
                            hook_errors.push(msg);
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("{}: {err}", hook.name);
                    ch.line(tag, format!("  error: {msg}"));
                    hook_errors.push(msg);
                }
            }
        } else {
            ch.line(
                tag,
                format!(
                    "  {}: custom user command enabled (no check command)",
                    hook.name
                ),
            );
            pkgs.push(hooks::package_from_unverified_hook(&id, &hook));
        }
    }

    if !hook_errors.is_empty() {
        let joined = format!("Custom hooks check: {}", hook_errors.join("; "));
        if pkgs.is_empty() {
            return Err(joined);
        }
        soft_errors.push(joined);
    }

    Ok(pkgs)
}
