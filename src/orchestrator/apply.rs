//! Multi-backend update execution (Apply) pipeline and failure summarization.

use std::collections::BTreeSet;
use std::path::Path;
use std::thread;
use std::time::Instant;

use async_channel::Sender;

use crate::backend::{
    self, brew, containers, dnf, flatpak, fwupd, gnome_extensions, hooks, mise, rpm_ostree, rustup,
    NativeOutcome, ProgressHint,
};
use crate::helper_protocol::HelperCommand;
use crate::model::{AdvisoryKind, ApplyMode, Package, PackageStatus, RetryAction, UpdateSource};
use crate::run_log::{
    sanitize_note, RunKind, RunLogEntry, SourceRunStatus, SourceRunSummary, RUN_LOG_SCHEMA_VERSION,
};
use crate::state::Event as StateEvent;

use super::runtime::{accept_helper_line, map_session_start_err};
use super::{
    begin_background_work, brew_program, container_program, elapsed_ms, format_run_banner,
    path_program, rpm_ostree_program, system_time_to_unix, CancelCheck, OrchestratorRuntime,
    SourceConfig, SystemRuntime, WorkCancel, WorkChannel, WorkerMsg,
};

struct SourceApplyResult {
    code: i32,
    log: String,
    native_reboot: bool,
    explicit_error: Option<String>,
    backend_used: &'static str,
    fallback_used: bool,
    skipped: bool,
    completed_implies_reboot: bool,
}

impl SourceApplyResult {
    fn new(source: UpdateSource) -> Self {
        Self {
            code: 0,
            log: String::new(),
            native_reboot: false,
            explicit_error: None,
            backend_used: default_apply_backend(source),
            fallback_used: false,
            skipped: false,
            completed_implies_reboot: false,
        }
    }

    fn skipped(source: UpdateSource) -> Self {
        let mut r = Self::new(source);
        r.skipped = true;
        r
    }

    fn finished(source: UpdateSource, code: i32, log: String, error: Option<String>) -> Self {
        Self::new(source).with_outcome(code, log, false, error)
    }

    fn with_outcome(
        mut self,
        code: i32,
        log: String,
        native_reboot: bool,
        explicit_error: Option<String>,
    ) -> Self {
        self.code = code;
        self.log = log;
        self.native_reboot = native_reboot;
        self.explicit_error = explicit_error;
        self
    }
}

fn apply_mode_key(mode: ApplyMode) -> &'static str {
    match mode {
        ApplyMode::Live => "live",
        ApplyMode::LiveAndReboot => "live-reboot",
        ApplyMode::OfflineOnReboot => "offline",
        ApplyMode::DownloadOnly => "download-only",
    }
}

fn unsupported_apply_mode_reason(label: &str, mode: ApplyMode) -> Option<String> {
    match mode {
        ApplyMode::DownloadOnly => Some(format!("Skipping {label} during Download Only mode.")),
        ApplyMode::OfflineOnReboot => Some(format!(
            "Skipping {label} during offline reboot transaction (apply live instead)."
        )),
        ApplyMode::Live | ApplyMode::LiveAndReboot => None,
    }
}

fn record_native_line(ch: &WorkChannel, tag: &str, native_log: &mut String, l: String) {
    native_log.push_str(&l);
    native_log.push('\n');
    ch.line(tag, l);
}

fn run_helper_fallback<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    source: UpdateSource,
    reason: &str,
    session_ensured: &mut bool,
    mut res: SourceApplyResult,
) -> SourceApplyResult {
    let (cmd, backend_used, fallback_msg) = match source {
        UpdateSource::Dnf => (
            HelperCommand::ApplyDnf,
            "dnf-cli",
            "dnf5daemon apply unavailable",
        ),
        UpdateSource::Firmware => (
            HelperCommand::ApplyFwupd,
            "fwupd-cli",
            "fwupd D-Bus apply unavailable",
        ),
        _ => unreachable!("only DNF and Firmware have --helper apply fallbacks"),
    };
    let tag = source.console_tag();
    res.backend_used = backend_used;
    res.fallback_used = true;
    eprintln!("[fedora-updater] {fallback_msg} ({reason}); falling back to helper");
    if !*session_ensured {
        if let Err(e) = runtime.ensure_session() {
            ch.line(tag, format!("error: {e}"));
            return res.with_outcome(-1, e.to_string(), false, None);
        }
        *session_ensured = true;
    }
    let (c, l) = run_helper_apply(ch, runtime, cmd, tag, source);
    res.with_outcome(c, l, false, None)
}

fn emit_item_status(
    ch: &WorkChannel,
    source: UpdateSource,
    package_name: String,
    status: PackageStatus,
    progress: Option<f64>,
    phase_label: impl Into<String>,
) {
    emit_progress_hint(
        ch,
        source,
        ProgressHint {
            package_name: Some(package_name),
            status: Some(status),
            progress,
            phase_label: Some(phase_label.into()),
            stage_current: None,
            stage_total: None,
        },
    );
}

/// Whether an apply request covers all discovered items per source or a partial
/// per-item subset for specific sources (used by fail-closed CLI fallback guards).
///
/// Deliberately has no [`Default`] implementation so callers must explicitly state
/// whether a package list is a full-source or selective apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyScope {
    /// Every discovered item for each included source is selected.
    Full,
    /// Sources included in the set have at least one discovered item deselected
    /// and therefore must never fall back to full-source CLI helper commands.
    Partial(BTreeSet<UpdateSource>),
}

impl ApplyScope {
    /// Construct an [`ApplyScope`] from a set of partially-selected sources
    /// ([`ApplyScope::Full`] when `partial_sources` is empty).
    pub fn from_partial_sources(partial_sources: BTreeSet<UpdateSource>) -> Self {
        if partial_sources.is_empty() {
            Self::Full
        } else {
            Self::Partial(partial_sources)
        }
    }

    /// True if `source` has unselected discovered items and must fail closed on CLI fallback.
    pub fn is_partial(&self, source: UpdateSource) -> bool {
        match self {
            Self::Full => false,
            Self::Partial(sources) => sources.contains(&source),
        }
    }
}

/// Complete, self-describing apply execution request.
///
/// Requires an explicit [`ApplyScope`] (no [`Default`] implementation) so callers
/// cannot accidentally omit partial-selection metadata and re-open CLI fallback
/// broadening.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplyRequest {
    pub packages: Vec<Package>,
    pub mode: ApplyMode,
    pub config: SourceConfig,
    pub scope: ApplyScope,
}

impl ApplyRequest {
    /// Construct a request with explicit packages, execution mode, source config, and scope.
    pub fn new(
        packages: Vec<Package>,
        mode: ApplyMode,
        config: SourceConfig,
        scope: ApplyScope,
    ) -> Self {
        Self {
            packages,
            mode,
            config,
            scope,
        }
    }

    /// Explicit full-source live apply across all enabled sources.
    pub fn full_live(packages: Vec<Package>) -> Self {
        Self::new(
            packages,
            ApplyMode::Live,
            SourceConfig::all_enabled(),
            ApplyScope::Full,
        )
    }

    /// Explicit full-source apply with a chosen [`ApplyMode`] and [`SourceConfig`].
    pub fn full_with_mode_and_config(
        packages: Vec<Package>,
        mode: ApplyMode,
        config: SourceConfig,
    ) -> Self {
        Self::new(packages, mode, config, ApplyScope::Full)
    }

    /// Whether this request can bypass our upfront `--helper` Polkit wait screen.
    pub fn skips_helper_auth_ui(&self, native_dnf: bool, native_fwupd: bool) -> bool {
        super::lifecycle::apply_skips_helper_auth_ui(
            &self.packages,
            self.mode,
            native_dnf,
            native_fwupd,
            &self.scope,
        )
    }
}

/// Whether CLI `dnf update -y` fallback via `--helper` is allowed.
///
/// Only full-source live/live-and-reboot DNF applies may fall back to the static
/// `/usr/bin/dnf update -y` helper command. Partial selections and non-live modes
/// (`DownloadOnly`, `OfflineOnReboot`) must fail closed when `dnf5daemon-server`
/// D-Bus is unavailable.
pub fn dnf_cli_fallback_allowed(mode: ApplyMode, scope: &ApplyScope) -> bool {
    !scope.is_partial(UpdateSource::Dnf)
        && matches!(mode, ApplyMode::Live | ApplyMode::LiveAndReboot)
}

/// Whether CLI `fwupdmgr update -y ...` fallback via `--helper` is allowed.
///
/// Only non-`DownloadOnly`, non-partial firmware applies may fall back to the static
/// `/usr/bin/fwupdmgr update -y ...` helper command.
pub fn fwupd_cli_fallback_allowed(mode: ApplyMode, scope: &ApplyScope) -> bool {
    mode != ApplyMode::DownloadOnly && !scope.is_partial(UpdateSource::Firmware)
}

/// Spawn [`execute_apply`] on a background thread against [`SystemRuntime`].
/// Reuses the shared helper session when still open (no second password).
pub fn run_apply(tx: Sender<WorkerMsg>, request: ApplyRequest) {
    let gen = begin_background_work();
    thread::spawn(move || {
        let cancel = CancelCheck::GlobalGen(gen);
        execute_apply_all_inner(&tx, request, &SystemRuntime, cancel);
    });
}

/// Spawn [`execute_apply`] on a background thread using a custom [`OrchestratorRuntime`].
pub fn run_apply_with<R: OrchestratorRuntime>(
    tx: Sender<WorkerMsg>,
    request: ApplyRequest,
    runtime: R,
) -> WorkCancel {
    let cancel = WorkCancel::new();
    let worker_cancel = cancel.clone();
    thread::spawn(move || {
        let token = CancelCheck::Token(worker_cancel);
        execute_apply_all_inner(&tx, request, &runtime, token);
    });
    cancel
}

/// Synchronously run the apply pipeline against `runtime` with explicit [`ApplyRequest`].
pub fn execute_apply<R: OrchestratorRuntime>(
    tx: &Sender<WorkerMsg>,
    request: ApplyRequest,
    runtime: &R,
    cancel: &WorkCancel,
) {
    let token = CancelCheck::Token(cancel.clone());
    execute_apply_all_inner(tx, request, runtime, token);
}

fn default_apply_backend(source: UpdateSource) -> &'static str {
    match source {
        UpdateSource::Dnf => "dnf5daemon",
        UpdateSource::RpmOstree => "rpm-ostree",
        UpdateSource::FlatpakUser | UpdateSource::FlatpakSystem => "libflatpak",
        UpdateSource::GnomeExtensions => "gnome-shell-dbus",
        UpdateSource::Homebrew => "brew",
        UpdateSource::Rustup => "rustup",
        UpdateSource::Mise => "mise",
        UpdateSource::Distrobox => "distrobox",
        UpdateSource::Toolbx => "toolbox",
        UpdateSource::CustomHook => "custom-hook",
        UpdateSource::Firmware => "fwupd-dbus",
    }
}

fn apply_dnf_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
    scope: &ApplyScope,
    session_ensured: &mut bool,
) -> Option<SourceApplyResult> {
    let source = UpdateSource::Dnf;
    let tag = source.console_tag();
    let dnf_pkgs: Vec<Package> = packages
        .iter()
        .filter(|p| p.source == source)
        .cloned()
        .collect();
    let work_cancel = ch.cancel.work_cancel();
    let mut native_log = String::new();
    let mut completed_implies_reboot = false;
    let outcome = runtime.apply_dnf_dbus(
        &dnf_pkgs,
        mode,
        &work_cancel,
        &mut |l| record_native_line(ch, tag, &mut native_log, l),
        &mut |draw| ch.live_line(tag, draw),
        &mut |hint| {
            if mode != ApplyMode::DownloadOnly
                && hint.status == Some(PackageStatus::Completed)
                && hint
                    .package_name
                    .as_deref()
                    .is_some_and(dnf::package_implies_reboot)
            {
                completed_implies_reboot = true;
            }
            emit_progress_hint(ch, source, hint);
        },
        &mut |tp| {
            ch.send(WorkerMsg::Throughput {
                bytes_per_sec: tp.bytes_per_sec,
                downloaded_bytes: tp.downloaded_bytes,
                total_bytes: tp.total_bytes,
            });
        },
    );
    let mut res = SourceApplyResult::new(source);
    res.completed_implies_reboot = completed_implies_reboot;
    match outcome {
        NativeOutcome::Handled(Ok(ok)) => {
            if ok.cancelled || !ch.is_current() {
                return None;
            }
            Some(res.with_outcome(0, native_log, ok.needs_reboot, None))
        }
        NativeOutcome::Handled(Err(reason)) => {
            log_native_apply_error(ch, tag, &mut native_log, &reason);
            Some(res.with_outcome(1, native_log, false, None))
        }
        NativeOutcome::Unavailable(reason) => {
            if !dnf_cli_fallback_allowed(mode, scope) {
                let detail = if reason.trim().is_empty() {
                    "service unavailable"
                } else {
                    reason.trim()
                };
                let msg = match mode {
                    ApplyMode::DownloadOnly => format!(
                        "DNF Download Only requires dnf5daemon-server D-Bus service ({detail}); refusing to fall back to live 'dnf update -y'."
                    ),
                    ApplyMode::OfflineOnReboot => format!(
                        "DNF offline update preparation requires dnf5daemon-server D-Bus service ({detail}); refusing to fall back to live 'dnf update -y'."
                    ),
                    ApplyMode::Live | ApplyMode::LiveAndReboot => format!(
                        "Selective DNF update requires dnf5daemon-server D-Bus service ({detail}); refusing to fall back to full 'dnf update -y'."
                    ),
                };
                log_native_apply_error(ch, tag, &mut native_log, &msg);
                return Some(res.with_outcome(-1, native_log, false, Some(msg)));
            }
            Some(run_helper_fallback(
                ch,
                runtime,
                source,
                &reason,
                session_ensured,
                res,
            ))
        }
    }
}

fn apply_rpm_ostree_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
) -> Option<SourceApplyResult> {
    let source = UpdateSource::RpmOstree;
    let tag = source.console_tag();
    if mode == ApplyMode::DownloadOnly {
        ch.line(
            tag,
            "Skipping Atomic OS deployment during Download Only mode.".into(),
        );
        return Some(SourceApplyResult::skipped(source));
    }
    if mode == ApplyMode::OfflineOnReboot {
        ch.line(
            tag,
            "Staging Atomic OS deployment for next boot (rpm-ostree upgrade)…".into(),
        );
    }
    let Some(ostree_bin) = rpm_ostree_program(runtime) else {
        let msg = "rpm-ostree executable not found";
        ch.line(tag, format!("error: {msg}"));
        return Some(SourceApplyResult::finished(
            source,
            -1,
            msg.to_string(),
            None,
        ));
    };
    let _active_guard = rpm_ostree::ApplyActiveGuard::enter();
    let work_cancel = ch.cancel.work_cancel();
    work_cancel.on_cancel(|| {
        let _ = rpm_ostree::cancel_active_transaction();
    });
    let env = rpm_ostree::NONINTERACTIVE_ENV;
    let (c, l) = run_local_apply_with_env(
        ch,
        runtime,
        &ostree_bin,
        &["upgrade"],
        env,
        Some(&work_cancel),
        tag,
        source,
    );
    if !ch.is_current() || work_cancel.is_cancelled() {
        let _ = runtime.cancel_rpm_ostree();
        return None;
    }
    let staged = c == 0 && rpm_ostree::detect_reboot_needed(&l, packages);
    Some(SourceApplyResult::new(source).with_outcome(c, l, staged, None))
}

fn apply_flatpak_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    source: UpdateSource,
    packages: &[Package],
    mode: ApplyMode,
) -> SourceApplyResult {
    let tag = source.console_tag();
    if mode == ApplyMode::DownloadOnly {
        ch.line(
            tag,
            format!(
                "Skipping {} install during Download Only mode.",
                source.label()
            ),
        );
        return SourceApplyResult::skipped(source);
    }
    // Apply the exact refs we listed at Check time, as the user.
    // (Running system flatpak as root via helper can disagree with
    // the user-session view and report "Nothing to update".)
    let user = source == UpdateSource::FlatpakUser;
    let refs: Vec<String> = packages
        .iter()
        .filter(|p| p.source == source)
        .filter_map(flatpak::update_ref_from_package)
        .collect();
    if refs.is_empty() {
        ch.line(tag, "No flatpak refs to update".into());
        return SourceApplyResult::new(source);
    }
    ch.line(
        tag,
        format!("Updating {} ref(s): {}", refs.len(), refs.join(", ")),
    );
    let work_cancel = ch.cancel.work_cancel();
    let mut native_log = String::new();
    let outcome = runtime.apply_flatpak_native(
        user,
        &refs,
        &work_cancel,
        &mut |l| record_native_line(ch, tag, &mut native_log, l),
        &mut |draw| ch.live_line(tag, draw),
        &mut |hint| emit_progress_hint(ch, source, hint),
    );
    let mut res = SourceApplyResult::new(source);
    match outcome {
        NativeOutcome::Handled(Ok(_)) => res.with_outcome(0, native_log, false, None),
        NativeOutcome::Handled(Err(reason)) => {
            log_native_apply_error(ch, tag, &mut native_log, &reason);
            res.with_outcome(1, native_log, false, None)
        }
        NativeOutcome::Unavailable(reason) => {
            res.backend_used = "flatpak-cli";
            res.fallback_used = true;
            eprintln!("[fedora-updater] libflatpak apply unavailable ({reason}); falling back to flatpak CLI");
            let args = flatpak::update_args_for_refs(user, &refs);
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let (c, l) = run_local_apply(ch, runtime, "flatpak", &arg_refs, tag, source);
            res.with_outcome(c, l, false, None)
        }
    }
}

fn apply_gnome_extensions_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
) -> Option<SourceApplyResult> {
    let source = UpdateSource::GnomeExtensions;
    let tag = source.console_tag();
    match mode {
        ApplyMode::DownloadOnly => {
            ch.line(
                tag,
                "Skipping GNOME Shell extension install during Download Only mode.".into(),
            );
            return Some(SourceApplyResult::skipped(source));
        }
        ApplyMode::OfflineOnReboot => {
            ch.line(tag, "Skipping GNOME Shell extensions during offline reboot transaction (apply live instead).".into());
            return Some(SourceApplyResult::skipped(source));
        }
        ApplyMode::Live | ApplyMode::LiveAndReboot => {}
    }
    let uuids = gnome_extensions::extension_uuids_from_packages(packages);
    if uuids.is_empty() {
        return Some(SourceApplyResult::new(source));
    }
    let work_cancel = ch.cancel.work_cancel();
    let mut native_log = String::new();
    let outcome = runtime.apply_gnome_extensions(
        &uuids,
        &work_cancel,
        &mut |l| record_native_line(ch, tag, &mut native_log, l),
        &mut |hint| emit_progress_hint(ch, source, hint),
    );
    match outcome {
        NativeOutcome::Handled(Ok(ok)) => {
            if ok.cancelled || !ch.is_current() {
                return None;
            }
            if ok.completed > 0 {
                let note = crate::presenter::GNOME_EXT_RELOGIN_NOTE;
                record_native_line(ch, tag, &mut native_log, note.to_string());
            }
            if ok.failed > 0 {
                if ok.errors.is_empty() {
                    let msg = format!("{} GNOME Shell extension update(s) failed", ok.failed);
                    log_native_apply_error(ch, tag, &mut native_log, &msg);
                } else {
                    for err in &ok.errors {
                        log_native_apply_error(ch, tag, &mut native_log, err);
                    }
                }
                Some(SourceApplyResult::finished(source, 1, native_log, None))
            } else {
                Some(SourceApplyResult::finished(source, 0, native_log, None))
            }
        }
        NativeOutcome::Handled(Err(reason)) => {
            log_native_apply_error(ch, tag, &mut native_log, &reason);
            Some(SourceApplyResult::finished(source, 1, native_log, None))
        }
        NativeOutcome::Unavailable(reason) => {
            let msg = if reason.trim().is_empty() {
                "GNOME Shell Extensions D-Bus service is unavailable".to_string()
            } else {
                reason
            };
            log_native_apply_error(ch, tag, &mut native_log, &msg);
            Some(SourceApplyResult::finished(source, -1, native_log, None))
        }
    }
}

fn apply_homebrew_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
) -> SourceApplyResult {
    let source = UpdateSource::Homebrew;
    let tag = source.console_tag();
    if mode == ApplyMode::OfflineOnReboot {
        ch.line(
            tag,
            "Skipping Homebrew during offline reboot transaction (apply live instead).".into(),
        );
        return SourceApplyResult::skipped(source);
    }
    let Some(brew_bin) = brew_program(runtime) else {
        let msg = "Homebrew (brew) executable not found";
        ch.line(tag, format!("error: {msg}"));
        return SourceApplyResult::finished(source, -1, msg.to_string(), None);
    };
    let names = brew::upgrade_names_from_packages(packages);
    if names.is_empty() {
        return SourceApplyResult::new(source);
    }
    let subcmd = if mode == ApplyMode::DownloadOnly {
        "fetch"
    } else {
        "upgrade"
    };
    let mut args = Vec::with_capacity(1 + names.len());
    args.push(subcmd);
    args.extend(names.iter().map(String::as_str));
    let work_cancel = ch.cancel.work_cancel();
    let env = brew::NONINTERACTIVE_NO_AUTO_UPDATE_ENV;
    let (c, l) = run_local_apply_with_env(
        ch,
        runtime,
        &brew_bin,
        &args,
        env,
        Some(&work_cancel),
        tag,
        source,
    );
    SourceApplyResult::finished(source, c, l, None)
}

fn apply_firmware_source<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
    scope: &ApplyScope,
    session_ensured: &mut bool,
    fw_apply_executed: &mut bool,
) -> SourceApplyResult {
    let source = UpdateSource::Firmware;
    let tag = source.console_tag();
    if mode == ApplyMode::DownloadOnly {
        ch.line(
            tag,
            "Skipping firmware flash during Download Only mode.".into(),
        );
        return SourceApplyResult::skipped(source);
    }
    let fw_pkgs: Vec<Package> = packages
        .iter()
        .filter(|p| p.source == source)
        .cloned()
        .collect();
    let mut native_log = String::new();
    let outcome = runtime.apply_fwupd_dbus(
        &fw_pkgs,
        &mut |l| record_native_line(ch, tag, &mut native_log, l),
        &mut |hint| emit_progress_hint(ch, source, hint),
    );
    let res = SourceApplyResult::new(source);
    match outcome {
        NativeOutcome::Handled(Ok(ok)) => {
            *fw_apply_executed = true;
            res.with_outcome(0, native_log, ok.needs_reboot, None)
        }
        NativeOutcome::Handled(Err(reason)) => {
            *fw_apply_executed = true;
            log_native_apply_error(ch, tag, &mut native_log, &reason);
            res.with_outcome(1, native_log, false, None)
        }
        NativeOutcome::Unavailable(reason) => {
            if !fwupd_cli_fallback_allowed(mode, scope) {
                let detail = if reason.trim().is_empty() {
                    "service unavailable"
                } else {
                    reason.trim()
                };
                let msg = format!(
                    "Selective firmware update requires fwupd D-Bus service ({detail}); refusing to fall back to full 'fwupdmgr update'."
                );
                log_native_apply_error(ch, tag, &mut native_log, &msg);
                return res.with_outcome(-1, native_log, false, Some(msg));
            }
            *fw_apply_executed = true;
            run_helper_fallback(ch, runtime, source, &reason, session_ensured, res)
        }
    }
}

fn execute_apply_all_inner<R: OrchestratorRuntime>(
    tx: &Sender<WorkerMsg>,
    request: ApplyRequest,
    runtime: &R,
    cancel: CancelCheck,
) {
    let ApplyRequest {
        packages,
        mode,
        config,
        scope,
    } = request;
    let run_started = Instant::now();
    let ch = WorkChannel { tx, cancel };
    let packages: Vec<Package> = packages
        .into_iter()
        .filter(|p| config.is_enabled(p.source))
        .collect();
    let sources = crate::model::sources_present(&packages);
    if sources.is_empty() {
        ch.event(StateEvent::Fail {
            title: "Nothing to apply".into(),
            detail: "Package list was empty.".into(),
            retry: RetryAction::CheckAgain,
        });
        return;
    }

    // Native dnf5daemon / fwupd D-Bus handles its own polkit, and Flatpak runs as the user.
    // Only allocate our helper session up front when CLI DNF or CLI fwupd fallback is permitted.
    let needs_dnf_helper = sources.contains(&UpdateSource::Dnf)
        && !runtime.dnf_dbus_available()
        && dnf_cli_fallback_allowed(mode, &scope);
    let needs_fw_helper = sources.contains(&UpdateSource::Firmware)
        && !runtime.fwupd_dbus_available()
        && fwupd_cli_fallback_allowed(mode, &scope);
    let mut session_ensured = false;
    if needs_dnf_helper || needs_fw_helper {
        if let Err(e) = runtime.ensure_session() {
            map_session_start_err(&ch, e, RetryAction::RetryApply);
            return;
        }
        session_ensured = true;
    }
    if !ch.is_current() {
        return;
    }
    ch.send(WorkerMsg::SessionStarted);
    let op_label = match mode {
        ApplyMode::Live => "Applying updates",
        ApplyMode::LiveAndReboot => "Applying updates (reboot after)",
        ApplyMode::OfflineOnReboot => "Scheduling offline updates",
        ApplyMode::DownloadOnly => "Downloading updates",
    };
    ch.line("orchestrator", format_run_banner(op_label));

    let mut overall_reboot = false;
    let mut fw_apply_executed = false;
    let mut source_runs: Vec<SourceRunSummary> = Vec::new();

    for source in &sources {
        if !ch.is_current() {
            return;
        }
        let source = *source;
        let tag = source.console_tag();
        let src_started = Instant::now();

        ch.line("orchestrator", format!("── Applying {} ──", source.label()));
        let phase_label = if mode == ApplyMode::DownloadOnly
            && matches!(source, UpdateSource::Dnf | UpdateSource::Homebrew)
        {
            "Downloading packages".into()
        } else {
            format!("Updating {}", source.label())
        };
        ch.event(StateEvent::ApplyProgress {
            source,
            package_hint: None,
            status_hint: None,
            progress: None,
            phase_label,
            stage_current: None,
            stage_total: None,
        });

        let result = match source {
            UpdateSource::Dnf => {
                apply_dnf_source(&ch, runtime, &packages, mode, &scope, &mut session_ensured)
            }
            UpdateSource::RpmOstree => apply_rpm_ostree_source(&ch, runtime, &packages, mode),
            UpdateSource::FlatpakUser | UpdateSource::FlatpakSystem => {
                Some(apply_flatpak_source(&ch, runtime, source, &packages, mode))
            }
            UpdateSource::GnomeExtensions => {
                apply_gnome_extensions_source(&ch, runtime, &packages, mode)
            }
            UpdateSource::Homebrew => Some(apply_homebrew_source(&ch, runtime, &packages, mode)),
            UpdateSource::Rustup => run_rustup_apply(&ch, runtime, &packages, mode),
            UpdateSource::Mise => run_mise_apply(&ch, runtime, &packages, mode),
            UpdateSource::Distrobox | UpdateSource::Toolbx => {
                run_container_apply(&ch, runtime, source, &packages, mode)
            }
            UpdateSource::CustomHook => {
                if mode == ApplyMode::DownloadOnly {
                    ch.line(
                        tag,
                        "Skipping custom user hooks during Download Only mode.".into(),
                    );
                    Some(SourceApplyResult::skipped(source))
                } else {
                    run_custom_hooks_apply(&ch, runtime, &packages, &config.custom_hooks)
                }
            }
            UpdateSource::Firmware => Some(apply_firmware_source(
                &ch,
                runtime,
                &packages,
                mode,
                &scope,
                &mut session_ensured,
                &mut fw_apply_executed,
            )),
        };

        let Some(res) = result else { return };
        if !ch.is_current() {
            return;
        }

        let detect_fallback_reboot =
            mode != ApplyMode::DownloadOnly && backend::detect_reboot(source, &res.log, &packages);
        let reboot = if mode == ApplyMode::DownloadOnly {
            false
        } else if res.code == 0 {
            res.native_reboot || detect_fallback_reboot
        } else {
            res.completed_implies_reboot
        };
        overall_reboot |= reboot;
        let error = if res.code == 0 {
            None
        } else {
            res.explicit_error
                .or_else(|| Some(summarize_apply_failure(source, &res.log, res.code)))
        };

        let src_pkgs: Vec<&Package> = packages.iter().filter(|p| p.source == source).collect();
        let src_security = src_pkgs
            .iter()
            .filter(|p| {
                p.advisories
                    .iter()
                    .any(|a| a.kind == AdvisoryKind::Security)
            })
            .count();
        let src_bytes: u64 = src_pkgs.iter().filter_map(|p| p.size_bytes).sum();
        let status = if res.skipped {
            SourceRunStatus::Skipped
        } else if res.code == 0 {
            SourceRunStatus::Ok
        } else {
            SourceRunStatus::Error
        };
        source_runs.push(SourceRunSummary {
            source: tag.to_string(),
            backend: res.backend_used.to_string(),
            status,
            duration_ms: elapsed_ms(src_started),
            items: if res.skipped { 0 } else { src_pkgs.len() },
            security: if res.skipped { 0 } else { src_security },
            bytes: if res.skipped { 0 } else { src_bytes },
            retried: false,
            fallback: res.fallback_used,
            dnf: None,
            note: error.as_deref().and_then(|e| {
                if source == UpdateSource::CustomHook {
                    Some("custom hook apply failed".into())
                } else {
                    sanitize_note(e)
                }
            }),
        });

        ch.event(StateEvent::BackendApplyDone {
            source,
            success: res.code == 0,
            needs_reboot: reboot,
            error,
        });
    }

    if !ch.is_current() {
        return;
    }

    if mode != ApplyMode::DownloadOnly
        && fw_apply_executed
        && sources.contains(&UpdateSource::Firmware)
    {
        match runtime.check_fwupd_reboot_dbus() {
            NativeOutcome::Handled(Ok(true)) => overall_reboot = true,
            NativeOutcome::Handled(Ok(false)) => {}
            NativeOutcome::Handled(Err(e)) => {
                ch.line("fwupd", format!("Reboot status check skipped: {e}"));
            }
            NativeOutcome::Unavailable(_) => {
                let allow_helper = session_ensured || fwupd_cli_fallback_allowed(mode, &scope);
                if allow_helper && (session_ensured || runtime.ensure_session().is_ok()) {
                    ch.line("fwupd", "Checking whether a reboot is needed…".into());
                    let mut log = String::new();
                    if let Ok(code) =
                        runtime.run_helper(HelperCommand::CheckFwupdReboot, &mut |l| {
                            accept_helper_line(&ch, "fwupd", &mut log, &l);
                        })
                    {
                        overall_reboot |= fwupd::parse_reboot_needed_output(&log, code);
                    }
                }
            }
        }
    }

    if !ch.is_current() {
        return;
    }

    ch.send(WorkerMsg::RunLogRecorded(RunLogEntry {
        v: RUN_LOG_SCHEMA_VERSION,
        ts: system_time_to_unix(runtime.now()),
        app_version: crate::APP_VERSION.to_string(),
        kind: RunKind::Apply,
        duration_ms: elapsed_ms(run_started),
        apply_mode: Some(apply_mode_key(mode).to_string()),
        sources: source_runs,
        needs_reboot: overall_reboot,
    }));

    // Keep elevated helper for further Checks / Applies in this app session.
    ch.event(StateEvent::ApplyComplete {
        needs_reboot: overall_reboot,
    });
}

fn run_container_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    source: UpdateSource,
    packages: &[Package],
    mode: ApplyMode,
) -> Option<SourceApplyResult> {
    let tag = source.console_tag();
    let (display_name, bin_name) = match source {
        UpdateSource::Distrobox => ("Distrobox containers", "distrobox"),
        UpdateSource::Toolbx => ("Toolbx containers", "toolbox"),
        _ => return Some(SourceApplyResult::new(source)),
    };
    if let Some(reason) = unsupported_apply_mode_reason(display_name, mode) {
        ch.line(tag, reason);
        return Some(SourceApplyResult::new(source));
    }
    let Some(bin) = container_program(runtime, source) else {
        let msg = format!("{bin_name} executable not found");
        ch.line(tag, format!("error: {msg}"));
        let err = Some(format!("{}: {msg}", source.label()));
        return Some(SourceApplyResult::finished(source, -1, msg, err));
    };
    let targets = containers::container_names_from_packages(packages, source);
    if targets.is_empty() {
        return Some(SourceApplyResult::new(source));
    }

    let work_cancel = ch.cancel.work_cancel();
    let mut full_log = String::new();
    let mut failed_errors = Vec::new();
    let label_prefix = format!("{}: ", source.label());

    for (_pkg_id, name) in targets {
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }
        ch.line(tag, format!("── Upgrading {name} ──"));
        emit_item_status(
            ch,
            source,
            name.clone(),
            PackageStatus::Installing,
            None,
            format!("Upgrading {name}"),
        );
        let args: Vec<&str> = match source {
            UpdateSource::Distrobox => vec!["upgrade", name.as_str()],
            UpdateSource::Toolbx => vec![
                "run",
                "--container",
                name.as_str(),
                "sudo",
                "dnf",
                "upgrade",
                "-y",
            ],
            _ => unreachable!(),
        };
        let mut per_log = String::new();
        let exec_res = runtime.run_cancellable_local_env(
            &bin,
            &args,
            containers::NONINTERACTIVE_ENV,
            Some(&work_cancel),
            &mut |l| {
                per_log.push_str(&l);
                per_log.push('\n');
                record_native_line(ch, tag, &mut full_log, l.clone());

                let mut hint = containers::parse_progress_line(&l);
                if hint.progress.is_some() || hint.phase_label.is_some() {
                    hint.package_name = Some(name.clone());
                    hint.status = match hint.status {
                        Some(PackageStatus::Downloading) => Some(PackageStatus::Downloading),
                        _ => Some(PackageStatus::Installing),
                    };
                    emit_progress_hint(ch, source, hint);
                }
            },
        );
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }
        match exec_res {
            Ok(0) => {
                ch.line(tag, format!("Container {name} upgraded."));
                emit_item_status(
                    ch,
                    source,
                    name,
                    PackageStatus::Completed,
                    Some(1.0),
                    "Complete",
                );
            }
            Ok(code) => {
                let base_reason = summarize_apply_failure(source, &per_log, code);
                let stripped = strip_prefix_ascii_ci(&base_reason, &label_prefix)
                    .unwrap_or(&base_reason)
                    .trim();
                let reason = if stripped.contains(&name) {
                    stripped.to_string()
                } else {
                    format!("{name}: {stripped}")
                };
                if !per_log
                    .lines()
                    .any(|l| strip_prefix_ascii_ci(l.trim(), "error:").is_some())
                {
                    ch.line(tag, format!("error: {reason}"));
                }
                failed_errors.push(reason);
                emit_item_status(ch, source, name, PackageStatus::Failed, None, "Failed");
            }
            Err(err) => {
                let reason = format!("{name}: {err}");
                ch.line(tag, format!("error: {reason}"));
                full_log.push_str(&reason);
                full_log.push('\n');
                failed_errors.push(reason);
                emit_item_status(ch, source, name, PackageStatus::Failed, None, "Failed");
            }
        }
    }

    if !ch.is_current() || work_cancel.is_cancelled() {
        return None;
    }
    if failed_errors.is_empty() {
        Some(SourceApplyResult::finished(source, 0, full_log, None))
    } else {
        let err = Some(format!("{}: {}", source.label(), failed_errors.join("; ")));
        Some(SourceApplyResult::finished(source, 1, full_log, err))
    }
}

fn run_rustup_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
) -> Option<SourceApplyResult> {
    let source = UpdateSource::Rustup;
    let tag = source.console_tag();
    if let Some(reason) = unsupported_apply_mode_reason("Rustup", mode) {
        ch.line(tag, reason);
        return Some(SourceApplyResult::new(source));
    }
    let Some(bin) = path_program(runtime.rustup_binary()) else {
        let msg = "rustup executable not found".to_string();
        ch.line(tag, format!("error: {msg}"));
        return Some(SourceApplyResult::finished(source, -1, msg, None));
    };
    let plan = rustup::split_apply_targets(None, packages, Some(Path::new(&bin)));
    if plan.toolchains.is_empty() && !plan.self_update {
        return Some(SourceApplyResult::new(source));
    }

    let work_cancel = ch.cancel.work_cancel();
    let mut combined_log = String::new();
    let mut exit_code = 0;

    if !plan.toolchains.is_empty() {
        let mut args = vec!["update", "--no-self-update"];
        args.extend(plan.toolchains.iter().map(String::as_str));
        let (code, log) = run_local_apply_with_env(
            ch,
            runtime,
            &bin,
            &args,
            &[],
            Some(&work_cancel),
            tag,
            source,
        );
        combined_log.push_str(&log);
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }
        if code != 0 {
            return Some(SourceApplyResult::finished(
                source,
                code,
                combined_log,
                None,
            ));
        }
        exit_code = code;
    }

    if plan.self_update {
        let (code, log) = run_local_apply_with_env(
            ch,
            runtime,
            &bin,
            &["self", "update"],
            &[],
            Some(&work_cancel),
            tag,
            source,
        );
        if !combined_log.is_empty() && !log.is_empty() {
            combined_log.push('\n');
        }
        combined_log.push_str(&log);
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }
        exit_code = code;
    }

    Some(SourceApplyResult::finished(
        source,
        exit_code,
        combined_log,
        None,
    ))
}

fn run_mise_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    mode: ApplyMode,
) -> Option<SourceApplyResult> {
    let source = UpdateSource::Mise;
    let tag = source.console_tag();
    if let Some(reason) = unsupported_apply_mode_reason("Mise", mode) {
        ch.line(tag, reason);
        return Some(SourceApplyResult::new(source));
    }
    let Some(bin) = path_program(runtime.mise_binary()) else {
        let msg = "mise executable not found".to_string();
        ch.line(tag, format!("error: {msg}"));
        return Some(SourceApplyResult::finished(source, -1, msg, None));
    };
    let names = mise::upgrade_names_from_packages(None, packages);
    if names.is_empty() {
        return Some(SourceApplyResult::new(source));
    }

    let mut args = Vec::with_capacity(1 + names.len());
    args.push("upgrade");
    args.extend(names.iter().map(String::as_str));
    let work_cancel = ch.cancel.work_cancel();
    let (code, log) = run_local_apply_with_env(
        ch,
        runtime,
        &bin,
        &args,
        mise::APPLY_ENV,
        Some(&work_cancel),
        tag,
        source,
    );
    if !ch.is_current() || work_cancel.is_cancelled() {
        return None;
    }
    Some(SourceApplyResult::finished(source, code, log, None))
}

fn run_custom_hooks_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    packages: &[Package],
    custom_hooks: &[hooks::CustomHook],
) -> Option<SourceApplyResult> {
    let source = UpdateSource::CustomHook;
    let tag = source.console_tag();
    let work_cancel = ch.cancel.work_cancel();
    let selected: Vec<&Package> = packages.iter().filter(|p| p.source == source).collect();
    if selected.is_empty() {
        return Some(SourceApplyResult::new(source));
    }

    let mut full_log = String::new();
    let mut failed_errors = Vec::new();

    for pkg in selected {
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }
        let resolved = hooks::resolve_hooks_for_packages(custom_hooks, &[pkg]);
        let Some((_, hook, name)) = resolved.into_iter().next() else {
            let reason = format!(
                "{}: custom hook is disabled or no longer configured",
                pkg.name
            );
            ch.line(tag, format!("error: {reason}"));
            full_log.push_str(&reason);
            full_log.push('\n');
            failed_errors.push(reason);
            emit_item_status(
                ch,
                source,
                pkg.name.clone(),
                PackageStatus::Failed,
                None,
                "Failed",
            );
            continue;
        };

        ch.line(
            tag,
            format!("── Running hook: {name} (unprivileged user) ──"),
        );
        emit_item_status(
            ch,
            source,
            name.clone(),
            PackageStatus::Installing,
            None,
            format!("Running {name}"),
        );

        let mut per_log = String::new();
        let exec_res = runtime.run_cancellable_local_env(
            "sh",
            &["-c", hook.apply_command.as_str()],
            &[],
            Some(&work_cancel),
            &mut |l| {
                per_log.push_str(&l);
                per_log.push('\n');
                record_native_line(ch, tag, &mut full_log, l.clone());

                let mut hint = backend::parse_progress(source, &l);
                if hint.status.is_some() || hint.progress.is_some() || hint.phase_label.is_some() {
                    if hint.package_name.is_none() {
                        hint.package_name = Some(name.clone());
                    }
                    emit_progress_hint(ch, source, hint);
                }
            },
        );
        if !ch.is_current() || work_cancel.is_cancelled() {
            return None;
        }

        match exec_res {
            Ok(0) => {
                emit_item_status(
                    ch,
                    source,
                    name,
                    PackageStatus::Completed,
                    Some(1.0),
                    "Complete",
                );
            }
            Ok(code) => {
                let reason = format!("{name}: exited with {code}");
                ch.line(tag, format!("error: {reason}"));
                failed_errors.push(reason);
                emit_item_status(ch, source, name, PackageStatus::Failed, None, "Failed");
            }
            Err(err) => {
                let reason = format!("{name}: {err}");
                ch.line(tag, format!("error: {reason}"));
                full_log.push_str(&reason);
                full_log.push('\n');
                failed_errors.push(reason);
                emit_item_status(ch, source, name, PackageStatus::Failed, None, "Failed");
            }
        }
    }

    if failed_errors.is_empty() {
        Some(SourceApplyResult::finished(source, 0, full_log, None))
    } else {
        let err = Some(format!("Custom hooks: {}", failed_errors.join("; ")));
        Some(SourceApplyResult::finished(source, 1, full_log, err))
    }
}

fn emit_progress_hint(ch: &WorkChannel, source: UpdateSource, hint: ProgressHint) {
    if hint.package_name.is_none()
        && hint.status.is_none()
        && hint.progress.is_none()
        && hint.phase_label.is_none()
    {
        return;
    }
    ch.event(StateEvent::ApplyProgress {
        source,
        package_hint: hint.package_name,
        status_hint: hint.status,
        progress: hint.progress,
        phase_label: hint.phase_label.unwrap_or_default(),
        stage_current: hint.stage_current,
        stage_total: hint.stage_total,
    });
}

pub(super) fn emit_progress_from_line(ch: &WorkChannel, source: UpdateSource, l: &str) {
    let hint = backend::parse_progress(source, l);
    emit_progress_hint(ch, source, hint);
}

fn run_helper_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    cmd: HelperCommand,
    tag: &str,
    source: UpdateSource,
) -> (i32, String) {
    let mut log = String::new();
    match runtime.run_helper(cmd, &mut |l| {
        let text = accept_helper_line(ch, tag, &mut log, &l);
        emit_progress_from_line(ch, source, &text);
    }) {
        Ok(code) => (code, log),
        Err(e) => {
            ch.line(tag, format!("error: {e}"));
            (-1, format!("{log}\n{e}"))
        }
    }
}

fn run_local_apply<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    program: &str,
    args: &[&str],
    tag: &str,
    source: UpdateSource,
) -> (i32, String) {
    run_local_apply_with_env(ch, runtime, program, args, &[], None, tag, source)
}

#[allow(clippy::too_many_arguments)]
fn run_local_apply_with_env<R: OrchestratorRuntime>(
    ch: &WorkChannel,
    runtime: &R,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    cancel: Option<&WorkCancel>,
    tag: &str,
    source: UpdateSource,
) -> (i32, String) {
    let mut log = String::new();
    let mut handle_line = |l: String| {
        record_native_line(ch, tag, &mut log, l.clone());
        emit_progress_from_line(ch, source, &l);
    };
    let result = if envs.is_empty() && cancel.is_none() {
        runtime.run_cancellable_local(program, args, &mut handle_line)
    } else {
        runtime.run_cancellable_local_env(program, args, envs, cancel, &mut handle_line)
    };
    match result {
        // "Nothing to update" is success (exit 0) — treat as ok even if unexpected.
        Ok(code) => (code, log),
        Err(e) => {
            ch.line(tag, format!("error: {e}"));
            (-1, e)
        }
    }
}

fn truncate_summary(s: &str, max_chars: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Emit a native backend error to the activity console once when the backend
/// returned `Err(reason)` without having already logged it via `on_line`.
fn log_native_apply_error(ch: &WorkChannel, tag: &str, native_log: &mut String, reason: &str) {
    let trimmed = reason.trim();
    if trimmed.is_empty() || native_log.contains(trimmed) {
        return;
    }
    let mut emitted = false;
    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let text = if !emitted && strip_prefix_ascii_ci(line, "error:").is_none() {
            format!("error: {line}")
        } else {
            line.to_string()
        };
        ch.line(tag, text);
        emitted = true;
    }
    native_log.push_str(trimmed);
    native_log.push('\n');
}

fn prefix_source(source: UpdateSource, msg: &str) -> String {
    let label_prefix = format!("{}:", source.label());
    if strip_prefix_ascii_ci(msg, &label_prefix).is_some() {
        msg.to_string()
    } else {
        format!("{label_prefix} {msg}")
    }
}

fn find_log_line(log: &str, mut pred: impl FnMut(&str) -> bool) -> Option<&str> {
    log.lines()
        .map(str::trim)
        .find(|line| pred(&line.to_ascii_lowercase()))
}

/// Extract a concise, user-facing failure reason from a backend apply log.
pub fn summarize_apply_failure(source: UpdateSource, log: &str, exit_code: i32) -> String {
    let lower_full = log.to_ascii_lowercase();
    if source == UpdateSource::Dnf {
        if lower_full.contains("/var/lib/rpm/.rpm.lock")
            || lower_full.contains("rpm database is locked")
            || lower_full.contains("could not acquire lock")
        {
            return "System: RPM database is locked by another process. Wait a moment and try again.".into();
        }
        if let Some(problem) = find_log_line(log, |l| {
            l.starts_with("problem ")
                || l.starts_with("problem:")
                || l.contains("nothing provides")
                || l.contains("cannot install")
        }) {
            return format!(
                "System: dependency conflict — {}",
                truncate_summary(problem, 140)
            );
        }
        if let Some(resolve) = find_log_line(log, |l| l.contains("failed to resolve")) {
            return format!(
                "System: dependency conflict — {}",
                truncate_summary(resolve, 140)
            );
        }
        if let Some(unpack) = find_log_line(log, |l| l.starts_with("unpack error:")) {
            return prefix_source(source, &truncate_summary(unpack, 160));
        }
        if let Some(scriptlet) = find_log_line(log, |l| {
            l.contains("scriptlet error") || l.contains("scriptlet failed")
        }) {
            return prefix_source(source, &truncate_summary(scriptlet, 160));
        }
    }

    if source == UpdateSource::RpmOstree {
        if lower_full.contains("transaction in progress")
            || lower_full.contains("active transaction")
            || lower_full.contains("already in progress")
        {
            return "System (Atomic): Another rpm-ostree transaction is already in progress. Wait a moment or cancel it and try again.".into();
        }
        if lower_full.contains("polkit")
            || lower_full.contains("not authorized")
            || lower_full.contains("permission denied")
            || lower_full.contains("authentication")
        {
            return "System (Atomic): Authorization cancelled or denied by rpm-ostreed.".into();
        }
        if let Some(conflict) = find_log_line(log, |l| {
            l.contains("could not depsolve")
                || l.contains("cannot install")
                || l.starts_with("problem ")
                || (l.contains("conflict") && !l.starts_with("error:"))
        }) {
            return format!(
                "System (Atomic): layered package conflict — {}",
                truncate_summary(conflict, 140)
            );
        }
    }

    if source == UpdateSource::Firmware {
        if let Some(batt) = find_log_line(log, |l| {
            (l.contains("battery") || l.contains("ac power"))
                && (l.contains("ac power")
                    || l.contains("threshold")
                    || l.contains("too low")
                    || l.contains("required"))
        }) {
            return prefix_source(source, &truncate_summary(batt, 160));
        }
        if lower_full.contains("battery")
            && (lower_full.contains("ac power")
                || lower_full.contains("threshold")
                || lower_full.contains("too low"))
        {
            return "Firmware: Connect AC power and try again (battery too low).".into();
        }
    }

    for line in log.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = strip_prefix_ascii_ci(line, "error:") {
            let rest = rest.trim();
            if !rest.is_empty() {
                return prefix_source(source, &truncate_summary(rest, 160));
            }
        }
    }

    if let Some(line) = find_log_line(log, |l| l.starts_with("failed") || l.starts_with("cannot "))
    {
        return prefix_source(source, &truncate_summary(line, 160));
    }

    if let Some(last) = log.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        return prefix_source(source, &truncate_summary(last, 160));
    }

    format!("{} update failed (exit {exit_code})", source.label())
}
