//! Orchestrator runtime abstraction, production host adapter, and helper wire helpers.

use std::path::PathBuf;
use std::time::SystemTime;

pub use crate::backend::NativeOutcome;
use crate::backend::{
    brew, containers, dnf_dbus, flatpak, fwupd_dbus, gnome_extensions, logind, mise, rpm_ostree,
    rustup, ProgressHint,
};
use crate::helper_protocol::{split_helper_line, HelperCommand, HelperOutput};
use crate::model::{ApplyMode, Package, RetryAction};
use crate::privilege::{
    run_cancellable_local_command, run_cancellable_local_command_env, run_local_command,
    with_session, SessionError, SessionEvent,
};
use crate::state::Event as StateEvent;

use super::config::command_exists;
use super::{WorkCancel, WorkChannel};

/// Host I/O abstraction used by the check, apply, and reboot pipelines.
pub trait OrchestratorRuntime: Send + 'static {
    fn ensure_session(&self) -> Result<(), SessionError>;
    fn run_helper(
        &self,
        cmd: HelperCommand,
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, SessionError>;
    fn run_local(
        &self,
        program: &str,
        args: &[&str],
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String>;
    fn run_cancellable_local(
        &self,
        program: &str,
        args: &[&str],
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String> {
        self.run_local(program, args, on_line)
    }
    fn run_cancellable_local_env(
        &self,
        program: &str,
        args: &[&str],
        _envs: &[(&str, &str)],
        _cancel: Option<&WorkCancel>,
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String> {
        self.run_cancellable_local(program, args, on_line)
    }
    fn is_ostree_booted(&self) -> bool {
        false
    }
    fn rpm_ostree_binary(&self) -> Option<PathBuf> {
        None
    }
    fn query_rpm_ostree_status(&self) -> NativeOutcome<rpm_ostree::OstreeStatus> {
        NativeOutcome::Unavailable("rpm-ostree status unavailable in test runtime".into())
    }
    fn cancel_rpm_ostree(&self) -> bool {
        false
    }
    fn brew_binary(&self) -> Option<PathBuf> {
        None
    }
    fn brew_available(&self) -> bool {
        self.brew_binary().is_some()
    }
    fn rustup_binary(&self) -> Option<PathBuf> {
        None
    }
    fn mise_binary(&self) -> Option<PathBuf> {
        None
    }
    fn distrobox_binary(&self) -> Option<PathBuf> {
        None
    }
    fn toolbox_binary(&self) -> Option<PathBuf> {
        None
    }
    fn gnome_extensions_available(&self) -> bool {
        false
    }
    fn check_gnome_extensions(
        &self,
        _on_line: &mut dyn FnMut(String),
    ) -> NativeOutcome<Vec<Package>> {
        NativeOutcome::Unavailable(
            "GNOME Shell Extensions D-Bus unavailable in test runtime".into(),
        )
    }
    fn apply_gnome_extensions(
        &self,
        _uuids: &[String],
        _cancel: &WorkCancel,
        _on_line: &mut dyn FnMut(String),
        _on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<gnome_extensions::GnomeExtensionsApplyOutcome> {
        NativeOutcome::Unavailable(
            "GNOME Shell Extensions D-Bus unavailable in test runtime".into(),
        )
    }
    fn query_flatpak(&self, user: bool) -> Result<flatpak::FlatpakCheck, String>;
    fn query_flatpak_unused(&self, _user: bool) -> NativeOutcome<Vec<flatpak::FlatpakListedRef>> {
        NativeOutcome::Unavailable("libflatpak unused query unavailable in test runtime".into())
    }
    fn has_flatpak_cli(&self) -> bool {
        false
    }
    fn apply_flatpak_native(
        &self,
        _user: bool,
        _refs: &[String],
        _cancel: &WorkCancel,
        _on_line: &mut dyn FnMut(String),
        _on_draw: &mut dyn FnMut(String),
        _on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<flatpak::FlatpakApplyOutcome> {
        NativeOutcome::Unavailable(
            "libflatpak transaction apply unavailable in test runtime".into(),
        )
    }
    fn dnf_dbus_available(&self) -> bool {
        false
    }
    fn check_dnf_dbus(&self, _on_line: &mut dyn FnMut(String)) -> NativeOutcome<Vec<Package>> {
        NativeOutcome::Unavailable("dnf5daemon D-Bus unavailable in test runtime".into())
    }
    fn check_dnf_dbus_with_report(
        &self,
        on_line: &mut dyn FnMut(String),
    ) -> NativeOutcome<dnf_dbus::DnfCheckReport> {
        match self.check_dnf_dbus(on_line) {
            NativeOutcome::Handled(Ok(packages)) => {
                NativeOutcome::Handled(Ok(dnf_dbus::DnfCheckReport {
                    packages,
                    meta: None,
                    retried: false,
                }))
            }
            NativeOutcome::Handled(Err(e)) => NativeOutcome::Handled(Err(e)),
            NativeOutcome::Unavailable(r) => NativeOutcome::Unavailable(r),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn apply_dnf_dbus(
        &self,
        _packages: &[Package],
        _mode: ApplyMode,
        _cancel: &WorkCancel,
        _on_line: &mut dyn FnMut(String),
        _on_draw: &mut dyn FnMut(String),
        _on_progress: &mut dyn FnMut(ProgressHint),
        _on_throughput: &mut dyn FnMut(dnf_dbus::ThroughputSample),
    ) -> NativeOutcome<dnf_dbus::DnfApplyOutcome> {
        NativeOutcome::Unavailable("dnf5daemon D-Bus unavailable in test runtime".into())
    }
    fn query_dnf_history(
        &self,
        _limit: i64,
    ) -> NativeOutcome<Vec<dnf_dbus::DnfHistoryTransaction>> {
        NativeOutcome::Unavailable("dnf5daemon D-Bus unavailable in test runtime".into())
    }
    fn query_fwupd_history(&self) -> NativeOutcome<Vec<fwupd_dbus::FwupdHistoryEntry>> {
        NativeOutcome::Unavailable("fwupd D-Bus unavailable in test runtime".into())
    }
    fn fwupd_dbus_available(&self) -> bool {
        false
    }
    fn check_fwupd_dbus(&self, _on_line: &mut dyn FnMut(String)) -> NativeOutcome<Vec<Package>> {
        NativeOutcome::Unavailable("fwupd D-Bus unavailable in test runtime".into())
    }
    fn apply_fwupd_dbus(
        &self,
        _packages: &[Package],
        _on_line: &mut dyn FnMut(String),
        _on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<fwupd_dbus::FwupdApplyOutcome> {
        NativeOutcome::Unavailable("fwupd D-Bus unavailable in test runtime".into())
    }
    fn check_fwupd_reboot_dbus(&self) -> NativeOutcome<bool> {
        NativeOutcome::Unavailable("fwupd D-Bus unavailable in test runtime".into())
    }
    fn reboot_preflight(&self) -> NativeOutcome<logind::RebootPreflight> {
        NativeOutcome::Unavailable("logind D-Bus unavailable in test runtime".into())
    }
    fn reboot_via_logind(&self, _on_line: &mut dyn FnMut(String)) -> NativeOutcome<()> {
        NativeOutcome::Unavailable("logind D-Bus unavailable in test runtime".into())
    }
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Production [`OrchestratorRuntime`] backed by OS processes, polkit helper, D-Bus, and libflatpak.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRuntime;

impl OrchestratorRuntime for SystemRuntime {
    fn ensure_session(&self) -> Result<(), SessionError> {
        with_session(|_s| Ok(()))
    }

    fn run_helper(
        &self,
        cmd: HelperCommand,
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, SessionError> {
        with_session(|session| {
            session.run_command(cmd, |ev| {
                if let SessionEvent::Line(l) = ev {
                    on_line(l);
                }
            })
        })
    }

    fn run_local(
        &self,
        program: &str,
        args: &[&str],
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String> {
        run_local_command(program, args, on_line).map_err(|e| e.to_string())
    }

    fn run_cancellable_local(
        &self,
        program: &str,
        args: &[&str],
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String> {
        run_cancellable_local_command(program, args, on_line).map_err(|e| e.to_string())
    }

    fn run_cancellable_local_env(
        &self,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
        cancel: Option<&WorkCancel>,
        on_line: &mut dyn FnMut(String),
    ) -> Result<i32, String> {
        run_cancellable_local_command_env(program, args, envs, cancel, on_line)
            .map_err(|e| e.to_string())
    }

    fn is_ostree_booted(&self) -> bool {
        rpm_ostree::is_ostree_booted()
    }
    fn rpm_ostree_binary(&self) -> Option<PathBuf> {
        rpm_ostree::find_rpm_ostree_binary()
    }
    fn query_rpm_ostree_status(&self) -> NativeOutcome<rpm_ostree::OstreeStatus> {
        rpm_ostree::query_status()
    }
    fn cancel_rpm_ostree(&self) -> bool {
        rpm_ostree::cancel_active_transaction()
    }
    fn brew_binary(&self) -> Option<PathBuf> {
        brew::find_brew_binary()
    }

    fn rustup_binary(&self) -> Option<PathBuf> {
        rustup::find_rustup_binary()
    }

    fn mise_binary(&self) -> Option<PathBuf> {
        mise::find_mise_binary()
    }

    fn distrobox_binary(&self) -> Option<PathBuf> {
        containers::find_distrobox_binary()
    }

    fn toolbox_binary(&self) -> Option<PathBuf> {
        containers::find_toolbox_binary()
    }

    fn gnome_extensions_available(&self) -> bool {
        gnome_extensions::is_available()
    }

    fn check_gnome_extensions(
        &self,
        on_line: &mut dyn FnMut(String),
    ) -> NativeOutcome<Vec<Package>> {
        gnome_extensions::check_updates(on_line)
    }

    fn apply_gnome_extensions(
        &self,
        uuids: &[String],
        cancel: &WorkCancel,
        on_line: &mut dyn FnMut(String),
        on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<gnome_extensions::GnomeExtensionsApplyOutcome> {
        gnome_extensions::apply_gnome_extensions(uuids, cancel, on_line, on_progress)
    }

    fn query_flatpak(&self, user: bool) -> Result<flatpak::FlatpakCheck, String> {
        flatpak::query_updates(user)
    }

    fn query_flatpak_unused(&self, user: bool) -> NativeOutcome<Vec<flatpak::FlatpakListedRef>> {
        flatpak::query_unused_refs(user)
    }

    fn has_flatpak_cli(&self) -> bool {
        command_exists("flatpak")
    }

    fn apply_flatpak_native(
        &self,
        user: bool,
        refs: &[String],
        cancel: &WorkCancel,
        on_line: &mut dyn FnMut(String),
        on_draw: &mut dyn FnMut(String),
        on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<flatpak::FlatpakApplyOutcome> {
        flatpak::apply_updates(user, refs, cancel, on_line, on_draw, on_progress)
    }

    fn dnf_dbus_available(&self) -> bool {
        dnf_dbus::is_available()
    }

    fn check_dnf_dbus(&self, on_line: &mut dyn FnMut(String)) -> NativeOutcome<Vec<Package>> {
        dnf_dbus::check_updates(on_line)
    }

    fn check_dnf_dbus_with_report(
        &self,
        on_line: &mut dyn FnMut(String),
    ) -> NativeOutcome<dnf_dbus::DnfCheckReport> {
        dnf_dbus::check_updates_with_report(on_line)
    }

    fn apply_dnf_dbus(
        &self,
        packages: &[Package],
        mode: ApplyMode,
        cancel: &WorkCancel,
        on_line: &mut dyn FnMut(String),
        on_draw: &mut dyn FnMut(String),
        on_progress: &mut dyn FnMut(ProgressHint),
        on_throughput: &mut dyn FnMut(dnf_dbus::ThroughputSample),
    ) -> NativeOutcome<dnf_dbus::DnfApplyOutcome> {
        dnf_dbus::apply_updates(
            packages,
            mode,
            cancel,
            on_line,
            on_draw,
            on_progress,
            on_throughput,
        )
    }

    fn query_dnf_history(&self, limit: i64) -> NativeOutcome<Vec<dnf_dbus::DnfHistoryTransaction>> {
        dnf_dbus::get_history(limit)
    }

    fn query_fwupd_history(&self) -> NativeOutcome<Vec<fwupd_dbus::FwupdHistoryEntry>> {
        fwupd_dbus::get_history()
    }

    fn fwupd_dbus_available(&self) -> bool {
        fwupd_dbus::is_available()
    }

    fn check_fwupd_dbus(&self, on_line: &mut dyn FnMut(String)) -> NativeOutcome<Vec<Package>> {
        fwupd_dbus::check_updates(on_line)
    }

    fn apply_fwupd_dbus(
        &self,
        packages: &[Package],
        on_line: &mut dyn FnMut(String),
        on_progress: &mut dyn FnMut(ProgressHint),
    ) -> NativeOutcome<fwupd_dbus::FwupdApplyOutcome> {
        fwupd_dbus::apply_updates(packages, on_line, on_progress)
    }

    fn check_fwupd_reboot_dbus(&self) -> NativeOutcome<bool> {
        fwupd_dbus::check_reboot_needed()
    }

    fn reboot_preflight(&self) -> NativeOutcome<logind::RebootPreflight> {
        logind::query_reboot_preflight()
    }

    fn reboot_via_logind(&self, on_line: &mut dyn FnMut(String)) -> NativeOutcome<()> {
        logind::request_reboot_interactive(on_line)
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Committed lines join `log`. Live `\r` updates update the console and the
/// progress parser, and stay out of the log so a redraw cannot be parsed as
/// a second package line.
pub(super) fn accept_helper_line(
    ch: &WorkChannel,
    tag: &str,
    log: &mut String,
    raw: &str,
) -> String {
    match split_helper_line(raw) {
        HelperOutput::Draw(text) => {
            ch.live_line(tag, text.clone());
            text
        }
        HelperOutput::Line(text) => {
            log.push_str(&text);
            log.push('\n');
            ch.line(tag, text.clone());
            text
        }
    }
}

pub(super) fn map_session_start_err(ch: &WorkChannel, e: SessionError, retry: RetryAction) {
    match e {
        SessionError::AuthDenied => ch.event(StateEvent::Fail {
            title: "Authentication cancelled".into(),
            detail: "polkit did not grant permission for the update helper.".into(),
            retry,
        }),
        other => ch.event(StateEvent::Fail {
            title: "Could not start privileged helper".into(),
            detail: other.to_string(),
            retry,
        }),
    }
}
