//! Sequential multi-backend check/apply using one privileged helper session.

mod apply;
mod check;
mod config;
mod lifecycle;
mod runtime;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_channel::Sender;

use crate::backend::{dnf_dbus, flatpak, rpm_ostree};
use crate::model::UpdateSource;
use crate::run_log::RunLogEntry;
use crate::state::Event as StateEvent;

pub use apply::{
    dnf_cli_fallback_allowed, execute_apply_all, execute_apply_all_with_mode,
    execute_apply_all_with_mode_and_config, execute_apply_all_with_options,
    fwupd_cli_fallback_allowed, run_apply_all, run_apply_all_with, run_apply_all_with_mode,
    run_apply_all_with_mode_and_config, run_apply_all_with_options,
    run_apply_all_with_runtime_mode, summarize_apply_failure,
};
pub use check::{
    execute_check_all, execute_check_all_with_config, run_check_all, run_check_all_with,
    run_check_all_with_config, run_check_with_config,
};
pub use config::{
    default_source_availability, default_source_availability_for_host, probe_source_availability,
    probe_source_availability_for_host, probe_source_availability_for_host_with,
    probe_source_availability_with, HostBinaryPaths, SourceAvailability, SourceConfig,
};
pub use lifecycle::{
    apply_skips_helper_auth_ui, apply_skips_helper_auth_ui_with_partial, can_skip_apply_auth_ui,
    can_skip_auth_ui, can_skip_check_auth_ui, check_requires_helper_auth, discover_cleanup,
    discover_cleanup_with, execute_load_history, execute_systemctl_reboot, load_history_system,
    reboot_failure_detail, release_privileges, run_cleanup, run_cleanup_with,
    run_systemctl_reboot, run_systemctl_reboot_with, session_started_event, CleanupRunOutcome,
    REBOOT_FAILED_TITLE, REBOOT_SPAWN_FAILED_TITLE,
};
pub use runtime::{NativeOutcome, OrchestratorRuntime, SystemRuntime};

#[derive(Debug, Clone)]
pub enum WorkerMsg {
    SessionStarted,
    ConsoleLine { tag: String, text: String },
    ConsoleDraw { tag: String, text: String },
    Throughput {
        bytes_per_sec: f64,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    RunLogRecorded(RunLogEntry),
    Event(StateEvent),
}

/// Incremented when a Check/Apply starts or the user cancels auth.
/// In-flight workers compare against the generation they captured at spawn.
static WORK_GEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_GLOBAL_CANCEL: Mutex<Option<WorkCancel>> = Mutex::new(None);

pub(super) fn begin_background_work() -> u64 {
    let gen = WORK_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let cancel = WorkCancel::new();
    let prev = {
        let mut guard = ACTIVE_GLOBAL_CANCEL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.replace(cancel)
    };
    if let Some(prev_cancel) = prev {
        prev_cancel.cancel();
    }
    gen
}

fn work_is_current(gen: u64) -> bool {
    WORK_GEN.load(Ordering::SeqCst) == gen
}

/// Invalidate in-flight Check/Apply after the user cancels the auth wait or clicks Stop.
pub fn cancel_background_work() {
    WORK_GEN.fetch_add(1, Ordering::SeqCst);
    let prev = {
        let mut guard = ACTIVE_GLOBAL_CANCEL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(prev_cancel) = prev {
        prev_cancel.cancel();
    }
    flatpak::cancel_active_transaction();
    dnf_dbus::cancel_active_transaction();
    rpm_ostree::cancel_active_transaction();
}

pub(super) fn send(tx: &Sender<WorkerMsg>, msg: WorkerMsg) {
    let _ = tx.send_blocking(msg);
}

pub(super) fn line(tx: &Sender<WorkerMsg>, tag: &str, text: String) {
    send(
        tx,
        WorkerMsg::ConsoleLine {
            tag: tag.into(),
            text,
        },
    );
}

type CancelHooks = Vec<Box<dyn FnOnce() + Send>>;

/// Per-run cancellation handle for injected [`OrchestratorRuntime`] workers
/// and native `libflatpak` `GCancellable` transactions.
#[derive(Clone, Default)]
pub struct WorkCancel {
    cancelled: Arc<AtomicBool>,
    hooks: Arc<Mutex<CancelHooks>>,
}

impl std::fmt::Debug for WorkCancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkCancel")
            .field("cancelled", &self.cancelled.load(Ordering::SeqCst))
            .finish()
    }
}

impl WorkCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let hooks = {
            let mut guard = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for hook in hooks {
            hook();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Register a one-shot hook executed immediately when this token is cancelled.
    pub fn on_cancel(&self, hook: impl FnOnce() + Send + 'static) {
        if self.is_cancelled() {
            hook();
            return;
        }
        let mut guard = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            drop(guard);
            hook();
        } else {
            guard.push(Box::new(hook));
        }
    }
}

#[derive(Clone)]
pub(super) enum CancelCheck {
    GlobalGen(u64),
    Token(WorkCancel),
}

impl CancelCheck {
    pub(super) fn is_current(&self) -> bool {
        match self {
            Self::GlobalGen(gen) => work_is_current(*gen),
            Self::Token(token) => !token.is_cancelled(),
        }
    }

    pub(super) fn work_cancel(&self) -> WorkCancel {
        match self {
            Self::Token(token) => token.clone(),
            Self::GlobalGen(_) => ACTIVE_GLOBAL_CANCEL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_default(),
        }
    }
}

/// Generation- or token-scoped sender so a cancelled worker stops emitting events.
pub(super) struct WorkChannel<'a> {
    pub(super) tx: &'a Sender<WorkerMsg>,
    pub(super) cancel: CancelCheck,
}

impl<'a> WorkChannel<'a> {
    pub(super) fn is_current(&self) -> bool {
        self.cancel.is_current()
    }

    pub(super) fn send(&self, msg: WorkerMsg) {
        if self.is_current() {
            send(self.tx, msg);
        }
    }

    pub(super) fn event(&self, ev: StateEvent) {
        self.send(WorkerMsg::Event(ev));
    }

    pub(super) fn line(&self, tag: &str, text: String) {
        self.send(WorkerMsg::ConsoleLine {
            tag: tag.into(),
            text,
        });
    }

    pub(super) fn live_line(&self, tag: &str, text: String) {
        self.send(WorkerMsg::ConsoleDraw {
            tag: tag.into(),
            text,
        });
    }
}

/// Opening Activity Log banner identifying the running Fedora Updater version and operation.
pub fn format_run_banner(operation: &str) -> String {
    format!("── Fedora Updater v{} · {operation} ──", crate::APP_VERSION)
}

pub(super) fn system_time_to_unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn path_program(path: Option<PathBuf>) -> Option<String> {
    path.map(|p| p.to_string_lossy().into_owned())
}

pub(super) fn rpm_ostree_program<R: OrchestratorRuntime>(runtime: &R) -> Option<String> {
    runtime
        .rpm_ostree_binary()
        .map(|path| path.to_string_lossy().into_owned())
}

pub(super) fn brew_program<R: OrchestratorRuntime>(runtime: &R) -> Option<String> {
    runtime
        .brew_binary()
        .map(|path| path.to_string_lossy().into_owned())
}

pub(super) fn container_program<R: OrchestratorRuntime>(
    runtime: &R,
    source: UpdateSource,
) -> Option<String> {
    match source {
        UpdateSource::Distrobox => runtime
            .distrobox_binary()
            .map(|path| path.to_string_lossy().into_owned()),
        UpdateSource::Toolbx => runtime
            .toolbox_binary()
            .map(|path| path.to_string_lossy().into_owned()),
        _ => None,
    }
}
