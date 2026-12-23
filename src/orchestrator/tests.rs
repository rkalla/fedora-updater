use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};

use crate::backend::{
    brew, containers, dnf_dbus, flatpak, hooks, rpm_ostree, NativeOutcome, ProgressHint,
};
use crate::helper_protocol::HelperCommand;
use crate::model::{ApplyMode, Package, RetryAction, UpdateSource};
use crate::privilege::SessionError;
use crate::run_log::{DnfRunMeta, RunKind, RunLogEntry, SourceRunStatus};
use crate::state::Event as StateEvent;

use super::apply::emit_progress_from_line;
use super::check::execute_check_all_inner;
use super::lifecycle::reboot_fail_event;
use super::runtime::{accept_helper_line, map_session_start_err};
use super::*;

    static WORK_GEN_LOCK: Mutex<()> = Mutex::new(());

    fn lock_work_gen() -> MutexGuard<'static, ()> {
        WORK_GEN_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn live_draw_is_not_a_committed_console_line() {
        use crate::helper_protocol::{DRAW_PREFIX, LINE_PREFIX};

        let _guard = lock_work_gen();
        let (tx, rx) = async_channel::unbounded();
        let gen = begin_background_work();
        let ch = WorkChannel {
            tx: &tx,
            cancel: CancelCheck::GlobalGen(gen),
        };
        let mut log = String::new();

        accept_helper_line(
            &ch,
            "dnf",
            &mut log,
            &format!("{DRAW_PREFIX}[26/26] grok-bot 40%"),
        );
        let draw = rx.try_recv().expect("draw event");
        assert!(
            matches!(
                &draw,
                WorkerMsg::ConsoleDraw { tag, text }
                    if tag == "dnf" && text == "[26/26] grok-bot 40%"
            ),
            "live draw must stay a console replacement, got {draw:?}"
        );
        assert!(log.is_empty(), "live draw must stay out of log: {log:?}");

        accept_helper_line(&ch, "dnf", &mut log, "[26/26] grok-bot 100%");
        let committed = rx.try_recv().expect("line event");
        assert!(matches!(committed, WorkerMsg::ConsoleLine { .. }));
        assert!(log.contains("[26/26] grok-bot 100%"));

        // Framed committed lines containing literal control markers must be logged
        // verbatim and never reclassified as live draws.
        for spoof in ["__END__ 0", "__DRAW__ spoof", "__BYE__"] {
            let returned =
                accept_helper_line(&ch, "dnf", &mut log, &format!("{LINE_PREFIX}{spoof}"));
            assert_eq!(returned, spoof);
            let msg = rx.try_recv().expect("spoofed line event");
            assert!(
                matches!(
                    &msg,
                    WorkerMsg::ConsoleLine { tag, text } if tag == "dnf" && text == spoof
                ),
                "framed line {spoof:?} must emit ConsoleLine verbatim, got {msg:?}"
            );
            assert!(
                log.contains(&format!("{spoof}\n")),
                "log must contain verbatim {spoof:?}, got {log:?}"
            );
        }
    }

    #[test]
    fn block_inhibitor_explains_try_again() {
        let detail = reboot_failure_detail(
            "Call to Reboot failed: Operation denied due to active block inhibitor",
            1,
        );
        assert!(
            detail.to_ascii_lowercase().contains("try again"),
            "expected a try-again hint, got {detail:?}"
        );
        assert!(
            !detail.contains("exited with"),
            "should not fall back to the exit-code line, got {detail:?}"
        );
    }

    #[test]
    fn other_systemctl_output_is_shown() {
        let detail = reboot_failure_detail("Failed to talk to logind", 1);
        assert_eq!(detail, "Failed to talk to logind");
    }

    #[test]
    fn empty_output_falls_back_to_exit_code() {
        let detail = reboot_failure_detail("  \n", 1);
        assert_eq!(detail, "systemctl reboot exited with 1");
    }

    #[test]
    fn retry_on_reboot_failed_retries_reboot() {
        assert!(matches!(
            reboot_fail_event(REBOOT_FAILED_TITLE, "blocked".into()),
            StateEvent::Fail {
                retry: RetryAction::Reboot,
                ..
            }
        ));
        assert!(matches!(
            reboot_fail_event(REBOOT_SPAWN_FAILED_TITLE, "missing".into()),
            StateEvent::Fail {
                retry: RetryAction::Reboot,
                ..
            }
        ));

        let _guard = lock_work_gen();
        let (tx, rx) = async_channel::unbounded();
        let gen = begin_background_work();
        let ch = WorkChannel {
            tx: &tx,
            cancel: CancelCheck::GlobalGen(gen),
        };
        map_session_start_err(&ch, SessionError::AuthDenied, RetryAction::CheckAgain);
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMsg::Event(StateEvent::Fail {
                retry: RetryAction::CheckAgain,
                ..
            }))
        ));

        map_session_start_err(&ch, SessionError::AuthDenied, RetryAction::RetryApply);
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerMsg::Event(StateEvent::Fail {
                retry: RetryAction::RetryApply,
                ..
            }))
        ));
    }

    #[test]
    fn summarize_apply_failure_extracts_actionable_causes() {
        let rpm_lock = summarize_apply_failure(
            UpdateSource::Dnf,
            "Waiting for process\nError: Could not acquire lock on /var/lib/rpm/.rpm.lock",
            1,
        );
        assert!(rpm_lock.contains("RPM database is locked"), "{rpm_lock}");

        let dep_conflict = summarize_apply_failure(
            UpdateSource::Dnf,
            "Failed to resolve the transaction:\nProblem 1: package foo requires bar\n",
            1,
        );
        assert!(dep_conflict.contains("dependency conflict"), "{dep_conflict}");
        assert!(dep_conflict.contains("Problem 1: package foo"), "{dep_conflict}");

        let battery = summarize_apply_failure(
            UpdateSource::Firmware,
            "Downloading…: 100.0%\nCannot update firmware while on battery power (battery level 18% < 25%); connect AC power and try again.\n",
            1,
        );
        assert!(battery.starts_with("Firmware:"), "{battery}");
        assert!(battery.contains("AC power"), "{battery}");

        let flatpak_err = summarize_apply_failure(
            UpdateSource::FlatpakUser,
            "Looking for updates…\nerror: Failed to update org.signal.Signal: Socket I/O timed out\n",
            1,
        );
        assert!(flatpak_err.starts_with("Apps:"), "{flatpak_err}");
        assert!(flatpak_err.contains("Socket I/O timed out"), "{flatpak_err}");
        assert!(!flatpak_err.starts_with("Apps: error:"), "{flatpak_err}");

        let scriptlet_err = summarize_apply_failure(
            UpdateSource::Dnf,
            "Upgrading glibc-0:2.43-10.fc44.x86_64\n\
             Scriptlet error (triggerin, exit 1) for systemd-0:259.10-1.fc44.x86_64\n\
             System: org.rpm.dnf.v0.rpm.Rpm.TransactionError: Transaction failed: Rpm transaction failed..\n",
            1,
        );
        assert!(
            scriptlet_err.contains("Scriptlet error (triggerin, exit 1)"),
            "{scriptlet_err}"
        );
        assert!(
            !scriptlet_err.contains("Rpm.TransactionError"),
            "{scriptlet_err}"
        );

        let unpack_err = summarize_apply_failure(
            UpdateSource::Dnf,
            "Unpack error: kernel-core-0:7.1.12-200.fc44.x86_64\n\
             Scriptlet error (post, exit 1) for foo\n",
            1,
        );
        assert!(unpack_err.contains("Unpack error:"), "{unpack_err}");

        let empty = summarize_apply_failure(UpdateSource::Dnf, "  \n", 137);
        assert_eq!(empty, "System update failed (exit 137)");
    }

    #[test]
    fn work_channel_drops_events_after_cancel() {
        let _guard = lock_work_gen();
        let (tx, rx) = async_channel::unbounded();
        let gen = begin_background_work();
        let ch = WorkChannel {
            tx: &tx,
            cancel: CancelCheck::GlobalGen(gen),
        };

        ch.line("dnf", "line before cancel".into());
        ch.live_line("dnf", "draw before cancel".into());
        emit_progress_from_line(
            &ch,
            UpdateSource::Dnf,
            "[1/2] Upgrading firefox-140.0-1.fc44.x86_64 50%",
        );

        cancel_background_work();

        ch.line("dnf", "line after cancel".into());
        ch.live_line("dnf", "draw after cancel".into());
        emit_progress_from_line(
            &ch,
            UpdateSource::Dnf,
            "[2/2] Upgrading kernel-6.14.11-300.fc44.x86_64 100%",
        );

        let mut drained = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            drained.push(msg);
        }
        assert_eq!(drained.len(), 3);
        assert!(matches!(
            &drained[0],
            WorkerMsg::ConsoleLine { text, .. } if text == "line before cancel"
        ));
        assert!(matches!(
            &drained[1],
            WorkerMsg::ConsoleDraw { text, .. } if text == "draw before cancel"
        ));
        assert!(matches!(
            &drained[2],
            WorkerMsg::Event(StateEvent::ApplyProgress {
                package_hint: Some(name),
                ..
            }) if name == "firefox"
        ));
    }

    struct CancellingGlobalRuntime {
        cancel_on_ensure_session: bool,
        cancel_on_check_dnf: bool,
        helper_calls: Mutex<Vec<HelperCommand>>,
    }

    impl OrchestratorRuntime for CancellingGlobalRuntime {
        fn ensure_session(&self) -> Result<(), SessionError> {
            if self.cancel_on_ensure_session {
                cancel_background_work();
            }
            Ok(())
        }

        fn run_helper(
            &self,
            cmd: HelperCommand,
            on_line: &mut dyn FnMut(String),
        ) -> Result<i32, SessionError> {
            self.helper_calls.lock().unwrap().push(cmd);
            if self.cancel_on_check_dnf && cmd == HelperCommand::CheckDnf {
                on_line("firefox.x86_64 140.0-1.fc44 updates".into());
                cancel_background_work();
                on_line("late-line-after-cancel".into());
            }
            Ok(0)
        }

        fn run_local(
            &self,
            _program: &str,
            _args: &[&str],
            _on_line: &mut dyn FnMut(String),
        ) -> Result<i32, String> {
            panic!("local command must not be called after cancel");
        }

        fn query_flatpak(&self, _user: bool) -> Result<flatpak::FlatpakCheck, String> {
            panic!("flatpak check must not be called after cancel");
        }
    }

    #[test]
    fn cancel_background_work_stops_global_gen_check_pipeline() {
        let _guard = lock_work_gen();

        // Cancel during ensure_session: emits nothing and never invokes CheckDnf.
        let (tx, rx) = async_channel::unbounded();
        let gen = begin_background_work();
        let rt_auth = CancellingGlobalRuntime {
            cancel_on_ensure_session: true,
            cancel_on_check_dnf: false,
            helper_calls: Mutex::new(Vec::new()),
        };
        execute_check_all_inner(
            &tx,
            &rt_auth,
            CancelCheck::GlobalGen(gen),
            &SourceConfig::all_enabled(),
        );
        assert!(rx.try_recv().is_err());
        assert!(rt_auth.helper_calls.lock().unwrap().is_empty());

        // Cancel mid-CheckDnf: drops late lines, emits no BackendCheckDone / CheckComplete.
        let (tx, rx) = async_channel::unbounded();
        let gen = begin_background_work();
        let rt_dnf = CancellingGlobalRuntime {
            cancel_on_ensure_session: false,
            cancel_on_check_dnf: true,
            helper_calls: Mutex::new(Vec::new()),
        };
        execute_check_all_inner(
            &tx,
            &rt_dnf,
            CancelCheck::GlobalGen(gen),
            &SourceConfig::all_enabled(),
        );
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg);
        }
        assert!(matches!(msgs.first(), Some(WorkerMsg::SessionStarted)));
        assert!(msgs.iter().any(|m| matches!(
            m,
            WorkerMsg::ConsoleLine { text, .. } if text == "firefox.x86_64 140.0-1.fc44 updates"
        )));
        assert!(!msgs.iter().any(|m| matches!(
            m,
            WorkerMsg::ConsoleLine { text, .. } if text == "late-line-after-cancel"
        )));
        assert!(!msgs
            .iter()
            .any(|m| matches!(m, WorkerMsg::Event(_))));
        assert_eq!(*rt_dnf.helper_calls.lock().unwrap(), vec![HelperCommand::CheckDnf]);
    }

    #[test]
    fn source_config_filters_and_detects_all_disabled() {
        let default_cfg = SourceConfig::default();
        assert!(!default_cfg.is_enabled(UpdateSource::Distrobox));
        assert!(!default_cfg.is_enabled(UpdateSource::Toolbx));
        assert!(default_cfg.is_enabled(UpdateSource::Dnf));
        assert!(default_cfg.is_enabled(UpdateSource::Rustup));
        assert!(default_cfg.is_enabled(UpdateSource::Mise));

        let mut cfg = SourceConfig::all_enabled();
        assert!(!cfg.all_disabled());
        assert!(!cfg.all_disabled_for_host(true));
        let expected_classic = vec![
            UpdateSource::Dnf,
            UpdateSource::FlatpakUser,
            UpdateSource::FlatpakSystem,
            UpdateSource::GnomeExtensions,
            UpdateSource::Homebrew,
            UpdateSource::Rustup,
            UpdateSource::Mise,
            UpdateSource::Distrobox,
            UpdateSource::Toolbx,
            UpdateSource::Firmware,
        ];
        assert_eq!(cfg.enabled_sources(), expected_classic);
        assert_eq!(cfg.enabled_sources_for_host(false), expected_classic);
        assert_eq!(
            cfg.enabled_sources_for_host(true),
            vec![
                UpdateSource::RpmOstree,
                UpdateSource::FlatpakUser,
                UpdateSource::FlatpakSystem,
                UpdateSource::GnomeExtensions,
                UpdateSource::Homebrew,
                UpdateSource::Rustup,
                UpdateSource::Mise,
                UpdateSource::Distrobox,
                UpdateSource::Toolbx,
                UpdateSource::Firmware,
            ]
        );

        cfg.disable("  FLATPAK  ");
        assert!(!cfg.is_enabled(UpdateSource::FlatpakUser));
        assert!(!cfg.is_enabled(UpdateSource::FlatpakSystem));
        assert!(cfg.is_enabled(UpdateSource::Dnf));
        assert!(cfg.is_enabled(UpdateSource::RpmOstree));
        assert!(cfg.is_enabled(UpdateSource::GnomeExtensions));
        assert!(cfg.is_enabled(UpdateSource::Homebrew));
        assert!(cfg.is_enabled(UpdateSource::Rustup));
        assert!(cfg.is_enabled(UpdateSource::Mise));
        assert!(cfg.is_enabled(UpdateSource::Distrobox));
        assert!(cfg.is_enabled(UpdateSource::Toolbx));
        assert!(cfg.is_enabled(UpdateSource::Firmware));
        assert_eq!(
            cfg.enabled_sources(),
            vec![
                UpdateSource::Dnf,
                UpdateSource::GnomeExtensions,
                UpdateSource::Homebrew,
                UpdateSource::Rustup,
                UpdateSource::Mise,
                UpdateSource::Distrobox,
                UpdateSource::Toolbx,
                UpdateSource::Firmware,
            ]
        );

        cfg.disable("dnf");
        cfg.disable("gnome-extensions");
        cfg.disable("homebrew");
        cfg.disable("rustup");
        cfg.disable("mise");
        cfg.disable("distrobox");
        cfg.disable("toolbx");
        cfg.disable("firmware");
        assert!(cfg.all_disabled());
        assert!(cfg.enabled_sources().is_empty());
        assert!(!cfg.all_disabled_for_host(true));
        cfg.disable("rpm-ostree");
        assert!(cfg.all_disabled_for_host(true));

        cfg.enable("flatpak");
        assert!(!cfg.all_disabled());
        assert!(!cfg.all_disabled_for_host(true));
        assert_eq!(
            cfg.enabled_sources(),
            vec![UpdateSource::FlatpakUser, UpdateSource::FlatpakSystem]
        );

        let from_keys = SourceConfig::from_disabled_keys([
            " ".into(),
            "Firmware".into(),
            "uv-tools".into(),
            "pipx".into(),
        ]);
        assert!(!from_keys.is_enabled(UpdateSource::Firmware));
        assert!(from_keys.disabled_keys == BTreeSet::from(["firmware".into()]));
        assert!(from_keys.is_enabled(UpdateSource::Dnf));
        assert!(from_keys.is_enabled(UpdateSource::GnomeExtensions));
        assert!(from_keys.is_enabled(UpdateSource::Homebrew));
        assert!(from_keys.is_enabled(UpdateSource::Rustup));
        assert!(from_keys.is_enabled(UpdateSource::Mise));
        assert!(!from_keys.is_enabled(UpdateSource::Distrobox));
        assert!(!from_keys.is_enabled(UpdateSource::Toolbx));

        let with_opt_in = SourceConfig::from_prefs([], ["  Toolbx  ".into()]);
        assert!(with_opt_in.is_enabled(UpdateSource::Toolbx));
        assert!(!with_opt_in.is_enabled(UpdateSource::Distrobox));
    }

    #[test]
    fn default_and_probed_source_availability_cover_all_pref_sources() {
        let defaults = default_source_availability();
        for src in UpdateSource::pref_sources() {
            let entry = defaults.get(src.pref_key()).expect("default availability");
            assert_eq!(entry.installed, src.installed_by_default());
            if src.installed_by_default() {
                assert_eq!(entry.subtitle, "Installed");
            } else {
                assert_eq!(entry.subtitle, "Not installed");
            }
        }

        let ostree_defaults = default_source_availability_for_host(true);
        assert!(ostree_defaults.contains_key("rpm-ostree"));
        assert!(!ostree_defaults.contains_key("dnf"));
        assert!(ostree_defaults["rpm-ostree"].installed);

        let probed_no_brew = probe_source_availability_with(true, false, None, false);
        assert_eq!(
            probed_no_brew.get("dnf").map(|s| s.subtitle.as_str()),
            Some("Installed (dnf5daemon D-Bus)")
        );
        assert!(probed_no_brew.get("dnf").unwrap().installed);
        assert!(probed_no_brew.contains_key("flatpak"));
        assert!(!probed_no_brew.get("gnome-extensions").unwrap().installed);
        assert_eq!(
            probed_no_brew.get("gnome-extensions").unwrap().subtitle,
            "Not available (requires GNOME Shell)"
        );
        for key in ["homebrew", "rustup", "mise", "distrobox", "toolbx"] {
            assert!(!probed_no_brew.get(key).unwrap().installed);
            assert_eq!(probed_no_brew.get(key).unwrap().subtitle, "Not installed");
        }
        assert!(probed_no_brew.contains_key("firmware"));

        let probed_with_brew_and_ext = probe_source_availability_with(
            true,
            false,
            Some(std::path::Path::new(brew::LINUXBREW_SYSTEM_PATH)),
            true,
        );
        assert!(probed_with_brew_and_ext.get("gnome-extensions").unwrap().installed);
        assert_eq!(
            probed_with_brew_and_ext
                .get("gnome-extensions")
                .unwrap()
                .subtitle,
            "Available (session D-Bus)"
        );
        assert!(probed_with_brew_and_ext.get("homebrew").unwrap().installed);
        assert_eq!(
            probed_with_brew_and_ext.get("homebrew").unwrap().subtitle,
            "Installed (/home/linuxbrew/.linuxbrew/bin/brew)"
        );

        let probed_ostree = probe_source_availability_for_host_with(
            true,
            false,
            true,
            false,
            HostBinaryPaths {
                rpm_ostree_bin: Some(std::path::Path::new(rpm_ostree::RPM_OSTREE_DEFAULT_PATH)),
                rustup_bin: Some(std::path::Path::new("/home/alice/.cargo/bin/rustup")),
                mise_bin: Some(std::path::Path::new("/home/alice/.local/bin/mise")),
                distrobox_bin: Some(std::path::Path::new(containers::DISTROBOX_DEFAULT_PATH)),
                toolbox_bin: Some(std::path::Path::new(containers::TOOLBOX_DEFAULT_PATH)),
                ..Default::default()
            },
        );
        assert!(!probed_ostree.contains_key("dnf"));
        assert!(probed_ostree["rpm-ostree"].installed);
        assert_eq!(
            probed_ostree["rpm-ostree"].subtitle,
            "Installed (/usr/bin/rpm-ostree)"
        );
        assert!(probed_ostree["rustup"].installed);
        assert_eq!(
            probed_ostree["rustup"].subtitle,
            "Installed (/home/alice/.cargo/bin/rustup)"
        );
        assert!(probed_ostree["mise"].installed);
        assert!(probed_ostree["distrobox"].installed);
        assert_eq!(
            probed_ostree["distrobox"].subtitle,
            "Updates installed containers when enabled"
        );
        assert!(probed_ostree["toolbx"].installed);
        assert_eq!(
            probed_ostree["toolbx"].subtitle,
            "Updates installed containers when enabled"
        );
        assert_eq!(
            probed_ostree["firmware"].subtitle,
            "Installed (fwupd D-Bus)"
        );
    }

    #[test]
    fn ostree_auth_ui_gates_skip_helper_except_cli_fwupd() {
        let cfg = SourceConfig::all_enabled();
        assert!(!check_requires_helper_auth(true, false, &cfg));
        assert!(check_requires_helper_auth(false, false, &cfg) || can_skip_check_auth_ui(false));
        assert!(!check_requires_helper_auth(false, true, &cfg));

        let ostree_pkg = Package::new_rpm_ostree(
            "upgraded",
            "mesa",
            "x86_64",
            Some("25.0".into()),
            "25.1",
            "fedora",
            "",
            None,
        );
        let fw_pkg = {
            let mut p = Package::new_dnf("UEFI dbx", "", "20241101", "fwupd");
            p.source = UpdateSource::Firmware;
            p
        };
        let dnf_pkg = Package::new_dnf("openssl", "x86_64", "3.2", "updates");

        assert!(apply_skips_helper_auth_ui(
            std::slice::from_ref(&ostree_pkg),
            ApplyMode::Live,
            false,
            false,
            &ApplyScope::Full,
        ));
        assert!(apply_skips_helper_auth_ui(
            &[ostree_pkg.clone(), fw_pkg.clone()],
            ApplyMode::Live,
            false,
            true,
            &ApplyScope::Full,
        ));
        assert!(!apply_skips_helper_auth_ui(
            &[ostree_pkg.clone(), fw_pkg.clone()],
            ApplyMode::Live,
            false,
            false,
            &ApplyScope::Full,
        ) || crate::privilege::session_is_alive());
        assert!(apply_skips_helper_auth_ui(
            &[ostree_pkg, fw_pkg],
            ApplyMode::DownloadOnly,
            false,
            false,
            &ApplyScope::Full,
        ));
        assert!(apply_skips_helper_auth_ui(
            &[dnf_pkg],
            ApplyMode::Live,
            true,
            false,
            &ApplyScope::Full,
        ));
    }

    #[test]
    fn cli_fallback_guards_and_helper_auth_ui_fail_closed() {
        let dnf_pkg = Package::new_dnf("openssl", "x86_64", "3.2", "updates");
        let mut fw_pkg = Package::new_dnf("UEFI dbx", "", "20241101", "fwupd");
        fw_pkg.source = UpdateSource::Firmware;
        let full = ApplyScope::from_partial_sources(BTreeSet::new());
        assert_eq!(full, ApplyScope::Full);
        let partial_dnf = ApplyScope::from_partial_sources(BTreeSet::from([UpdateSource::Dnf]));
        let partial_fw = ApplyScope::from_partial_sources(BTreeSet::from([UpdateSource::Firmware]));

        // Pure DNF fallback rules.
        assert!(dnf_cli_fallback_allowed(ApplyMode::Live, &full));
        assert!(dnf_cli_fallback_allowed(ApplyMode::LiveAndReboot, &full));
        assert!(!dnf_cli_fallback_allowed(ApplyMode::DownloadOnly, &full));
        assert!(!dnf_cli_fallback_allowed(
            ApplyMode::OfflineOnReboot,
            &full
        ));
        for mode in [
            ApplyMode::Live,
            ApplyMode::LiveAndReboot,
            ApplyMode::OfflineOnReboot,
            ApplyMode::DownloadOnly,
        ] {
            assert!(!dnf_cli_fallback_allowed(mode, &partial_dnf));
            assert!(
                dnf_cli_fallback_allowed(mode, &partial_fw)
                    == matches!(mode, ApplyMode::Live | ApplyMode::LiveAndReboot)
            );
        }

        // Pure Firmware fallback rules.
        assert!(fwupd_cli_fallback_allowed(ApplyMode::Live, &full));
        assert!(fwupd_cli_fallback_allowed(ApplyMode::LiveAndReboot, &full));
        assert!(fwupd_cli_fallback_allowed(
            ApplyMode::OfflineOnReboot,
            &full
        ));
        assert!(!fwupd_cli_fallback_allowed(ApplyMode::DownloadOnly, &full));
        for mode in [
            ApplyMode::Live,
            ApplyMode::LiveAndReboot,
            ApplyMode::OfflineOnReboot,
            ApplyMode::DownloadOnly,
        ] {
            assert!(!fwupd_cli_fallback_allowed(mode, &partial_fw));
            assert!(fwupd_cli_fallback_allowed(mode, &partial_dnf) == (mode != ApplyMode::DownloadOnly));
        }

        // Helper auth UI must be skipped whenever CLI fallback is disallowed.
        assert!(apply_skips_helper_auth_ui(
            std::slice::from_ref(&dnf_pkg),
            ApplyMode::DownloadOnly,
            false,
            false,
            &full,
        ));
        assert!(apply_skips_helper_auth_ui(
            std::slice::from_ref(&dnf_pkg),
            ApplyMode::OfflineOnReboot,
            false,
            false,
            &full,
        ));
        assert!(apply_skips_helper_auth_ui(
            std::slice::from_ref(&dnf_pkg),
            ApplyMode::Live,
            false,
            false,
            &partial_dnf
        ));
        assert!(apply_skips_helper_auth_ui(
            std::slice::from_ref(&fw_pkg),
            ApplyMode::Live,
            false,
            false,
            &partial_fw
        ));
        assert!(
            !apply_skips_helper_auth_ui(
                std::slice::from_ref(&dnf_pkg),
                ApplyMode::Live,
                false,
                false,
                &full,
            ) || crate::privilege::session_is_alive()
        );
        assert!(
            !apply_skips_helper_auth_ui(
                std::slice::from_ref(&dnf_pkg),
                ApplyMode::LiveAndReboot,
                false,
                false,
                &full,
            ) || crate::privilege::session_is_alive()
        );
        assert!(
            !apply_skips_helper_auth_ui(
                std::slice::from_ref(&fw_pkg),
                ApplyMode::Live,
                false,
                false,
                &full,
            ) || crate::privilege::session_is_alive()
        );
    }

    #[test]
    fn source_config_custom_hooks_activate_only_when_enabled_valid_hooks_exist() {
        let mut cfg = SourceConfig::all_enabled();
        assert!(!cfg.is_enabled(UpdateSource::CustomHook));

        cfg = cfg.with_custom_hooks(vec![hooks::CustomHook {
            name: "Disabled".into(),
            check_command: None,
            apply_command: "echo skip".into(),
            enabled: false,
        }]);
        assert!(!cfg.is_enabled(UpdateSource::CustomHook));

        cfg = cfg.with_custom_hooks(vec![hooks::CustomHook {
            name: "Cargo update".into(),
            check_command: Some("cargo install-update --list".into()),
            apply_command: "cargo install-update -a".into(),
            enabled: true,
        }]);
        assert!(cfg.is_enabled(UpdateSource::CustomHook));

        cfg.disable("custom-hooks");
        assert!(!cfg.is_enabled(UpdateSource::CustomHook));
    }

    #[derive(Default)]
    struct CleanupAndHookTestRuntime {
        ensure_calls: std::sync::atomic::AtomicUsize,
        helper_calls: std::sync::atomic::AtomicUsize,
        unused_user: Mutex<VecDeque<NativeOutcome<Vec<flatpak::FlatpakListedRef>>>>,
        unused_system: Mutex<VecDeque<NativeOutcome<Vec<flatpak::FlatpakListedRef>>>>,
        local_cmds: Mutex<Vec<(String, Vec<String>)>>,
        local_results: Mutex<VecDeque<(i32, Vec<String>)>>,
        brew_path: Option<PathBuf>,
    }

    impl OrchestratorRuntime for CleanupAndHookTestRuntime {
        fn ensure_session(&self) -> Result<(), SessionError> {
            self.ensure_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn run_helper(
            &self,
            _cmd: HelperCommand,
            _on_line: &mut dyn FnMut(String),
        ) -> Result<i32, SessionError> {
            self.helper_calls.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        fn run_local(
            &self,
            _program: &str,
            _args: &[&str],
            _on_line: &mut dyn FnMut(String),
        ) -> Result<i32, String> {
            Ok(0)
        }

        fn run_cancellable_local(
            &self,
            program: &str,
            args: &[&str],
            on_line: &mut dyn FnMut(String),
        ) -> Result<i32, String> {
            self.local_cmds.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            let (code, lines) = self
                .local_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((0, Vec::new()));
            for l in lines {
                on_line(l);
            }
            Ok(code)
        }

        fn brew_binary(&self) -> Option<PathBuf> {
            self.brew_path.clone()
        }

        fn query_flatpak(&self, _user: bool) -> Result<flatpak::FlatpakCheck, String> {
            Ok(flatpak::FlatpakCheck {
                packages: Vec::new(),
                warning: None,
            })
        }

        fn query_flatpak_unused(
            &self,
            user: bool,
        ) -> NativeOutcome<Vec<flatpak::FlatpakListedRef>> {
            let queue = if user {
                &self.unused_user
            } else {
                &self.unused_system
            };
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| NativeOutcome::Handled(Ok(Vec::new())))
        }
    }

    #[test]
    fn cleanup_discovery_and_execution_never_call_helper_and_refresh_state() {
        let rt = CleanupAndHookTestRuntime {
            brew_path: Some(PathBuf::from("/home/linuxbrew/.linuxbrew/bin/brew")),
            ..Default::default()
        };
        let fp_ref = flatpak::FlatpakListedRef {
            formatted_ref: "runtime/org.gnome.Platform/x86_64/45".into(),
            name: "GNOME Platform".into(),
            arch: "x86_64".into(),
            branch: "45".into(),
            version: "45".into(),
            origin: "flathub".into(),
            summary: None,
            installed_size_bytes: Some(800_000_000),
        };
        rt.unused_user
            .lock()
            .unwrap()
            .push_back(NativeOutcome::Handled(Ok(vec![fp_ref])));
        rt.unused_user
            .lock()
            .unwrap()
            .push_back(NativeOutcome::Handled(Ok(Vec::new())));
        rt.unused_system
            .lock()
            .unwrap()
            .push_back(NativeOutcome::Handled(Ok(Vec::new())));
        rt.unused_system
            .lock()
            .unwrap()
            .push_back(NativeOutcome::Handled(Ok(Vec::new())));

        let mut local = rt.local_results.lock().unwrap();
        // 1) Initial discovery: brew autoremove --dry-run
        local.push_back((0, vec!["==> Would autoremove 1 unneeded formulae:".into(), "gdbm (2.0 MB)".into()]));
        // 2) Cleanup apply: flatpak uninstall --user --unused -y --noninteractive
        local.push_back((0, vec!["Uninstalling runtime/org.gnome.Platform/x86_64/45".into()]));
        // 3) Cleanup apply: brew autoremove
        local.push_back((0, vec!["Uninstalling gdbm...".into()]));
        // 4) Post-cleanup refresh: brew autoremove --dry-run (empty)
        local.push_back((0, vec!["==> No unneeded formulae to autoremove.".into()]));
        drop(local);

        let cfg = SourceConfig::default();
        let plan = discover_cleanup_with(&rt, &cfg, None).expect("cleanup discovery");
        assert_eq!(plan.len(), 2);
        assert!(plan.known_reclaimable_bytes() >= 802_000_000);

        let (tx, rx) = async_channel::unbounded();
        let outcome = run_cleanup_with(&rt, &plan, &cfg, None, Some(&tx));
        assert!(!outcome.cancelled);
        assert!(outcome.failed_steps.is_empty());
        assert_eq!(outcome.removed_count, 2);
        assert!(outcome.remaining_plan.is_empty());
        assert_eq!(rt.ensure_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rt.helper_calls.load(Ordering::SeqCst), 0);
        let mut logged = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let WorkerMsg::ConsoleLine { text, .. } = msg {
                logged.push(text);
            }
        }
        assert!(logged.iter().any(|l| l.contains("Uninstalling gdbm")));
    }

    #[test]
    fn custom_hooks_check_apply_and_cancellation_run_strictly_unprivileged() {
        let rt = CleanupAndHookTestRuntime::default();
        {
            let mut local = rt.local_results.lock().unwrap();
            // Checked hook 1 reports updates.
            local.push_back((0, vec!["bat 0.24 -> 0.25".into()]));
            // Checked hook 2 reports up-to-date.
            local.push_back((0, Vec::new()));
            // Apply checked hook 1 + unverified hook 3.
            local.push_back((0, vec!["Updated bat 100%".into()]));
            local.push_back((0, vec!["Synced dotfiles".into()]));
        }

        let cfg = SourceConfig::from_prefs(
            [
                "dnf",
                "rpm-ostree",
                "flatpak",
                "gnome-extensions",
                "homebrew",
                "rustup",
                "mise",
                "firmware",
            ]
            .into_iter()
            .map(String::from),
            [],
        )
        .with_custom_hooks(vec![
            hooks::CustomHook {
                name: "Cargo tools".into(),
                check_command: Some("cargo install-update --list".into()),
                apply_command: "sudo dnf upgrade -y && cargo install-update -a".into(),
                enabled: true,
            },
            hooks::CustomHook {
                name: "Neovim plugins".into(),
                check_command: Some("nvim --headless +Lazy check".into()),
                apply_command: "nvim --headless +Lazy sync +qa".into(),
                enabled: true,
            },
            hooks::CustomHook {
                name: "Chezmoi".into(),
                check_command: None,
                apply_command: "chezmoi update".into(),
                enabled: true,
            },
        ]);

        let (tx, rx) = async_channel::unbounded();
        let cancel = WorkCancel::new();
        execute_check_all_with_config(&tx, &rt, &cancel, &cfg);
        let mut checked_pkgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let WorkerMsg::Event(StateEvent::CheckComplete { packages, .. }) = msg {
                checked_pkgs = packages;
            }
        }
        assert_eq!(checked_pkgs.len(), 2);
        assert!(checked_pkgs.iter().all(|p| p.source == UpdateSource::CustomHook));
        assert_eq!(rt.ensure_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rt.helper_calls.load(Ordering::SeqCst), 0);

        let (tx2, rx2) = async_channel::unbounded();
        execute_apply(
            &tx2,
            ApplyRequest::full_with_mode_and_config(checked_pkgs, ApplyMode::Live, cfg),
            &rt,
            &cancel,
        );
        let mut apply_done = false;
        let mut hook_apply_ok = false;
        while let Ok(msg) = rx2.try_recv() {
            match msg {
                WorkerMsg::Event(StateEvent::BackendApplyDone {
                    source: UpdateSource::CustomHook,
                    success,
                    ..
                }) => {
                    assert!(success);
                    hook_apply_ok = true;
                }
                WorkerMsg::Event(StateEvent::ApplyComplete { needs_reboot }) => {
                    assert!(!needs_reboot);
                    apply_done = true;
                }
                _ => {}
            }
        }
        assert!(hook_apply_ok);
        assert!(apply_done);
        assert_eq!(rt.ensure_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rt.helper_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn check_and_apply_emit_structured_run_log_entries() {
        struct RunLogTestRuntime;
        impl OrchestratorRuntime for RunLogTestRuntime {
            fn ensure_session(&self) -> Result<(), SessionError> {
                Ok(())
            }
            fn run_helper(
                &self,
                _cmd: HelperCommand,
                _on_line: &mut dyn FnMut(String),
            ) -> Result<i32, SessionError> {
                Ok(0)
            }
            fn run_local(
                &self,
                _program: &str,
                _args: &[&str],
                _on_line: &mut dyn FnMut(String),
            ) -> Result<i32, String> {
                Ok(0)
            }
            fn query_flatpak(&self, _user: bool) -> Result<flatpak::FlatpakCheck, String> {
                Ok(flatpak::FlatpakCheck {
                    packages: Vec::new(),
                    warning: None,
                })
            }
            fn dnf_dbus_available(&self) -> bool {
                true
            }
            fn check_dnf_dbus_with_report(
                &self,
                _on_line: &mut dyn FnMut(String),
            ) -> NativeOutcome<dnf_dbus::DnfCheckReport> {
                let mut pkg = Package::new_dnf("curl", "x86_64", "8.18.0-16.fc44", "updates");
                pkg.size_bytes = Some(204_800);
                NativeOutcome::Handled(Ok(dnf_dbus::DnfCheckReport {
                    packages: vec![pkg],
                    meta: Some(DnfRunMeta {
                        repos_total: 13,
                        repos_refreshed: 2,
                        updates_repomd_ts: Some(1_796_693_035),
                        raced_repos: Vec::new(),
                    }),
                    retried: true,
                }))
            }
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
                NativeOutcome::Handled(Ok(dnf_dbus::DnfApplyOutcome {
                    needs_reboot: false,
                    offline_scheduled: false,
                    download_only: false,
                    cancelled: false,
                }))
            }
        }

        let rt = RunLogTestRuntime;
        let cfg = SourceConfig::from_disabled_keys([
            "flatpak".into(),
            "gnome-extensions".into(),
            "homebrew".into(),
            "rustup".into(),
            "mise".into(),
            "firmware".into(),
        ]);
        let cancel = WorkCancel::new();

        let (tx, rx) = async_channel::unbounded();
        execute_check_all_with_config(&tx, &rt, &cancel, &cfg);
        let mut check_log: Option<RunLogEntry> = None;
        let mut discovered = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::RunLogRecorded(entry) => check_log = Some(entry),
                WorkerMsg::Event(StateEvent::CheckComplete { packages, .. }) => {
                    discovered = packages;
                }
                _ => {}
            }
        }
        let check_log = check_log.expect("check must emit RunLogRecorded");
        assert_eq!(check_log.kind, RunKind::Check);
        assert_eq!(check_log.sources.len(), 1);
        assert_eq!(check_log.sources[0].source, "dnf");
        assert_eq!(check_log.sources[0].backend, "dnf5daemon");
        assert!(!check_log.sources[0].fallback);
        assert!(check_log.sources[0].retried);
        assert_eq!(check_log.sources[0].items, 1);
        assert_eq!(check_log.sources[0].bytes, 204_800);
        let dnf_meta = check_log.sources[0].dnf.as_ref().expect("dnf meta");
        assert_eq!(dnf_meta.repos_total, 13);
        assert_eq!(dnf_meta.repos_refreshed, 2);
        assert_eq!(dnf_meta.updates_repomd_ts, Some(1_796_693_035));

        let (tx2, rx2) = async_channel::unbounded();
        execute_apply(
            &tx2,
            ApplyRequest::full_with_mode_and_config(discovered, ApplyMode::Live, cfg),
            &rt,
            &cancel,
        );
        let mut apply_log: Option<RunLogEntry> = None;
        while let Ok(msg) = rx2.try_recv() {
            if let WorkerMsg::RunLogRecorded(entry) = msg {
                apply_log = Some(entry);
            }
        }
        let apply_log = apply_log.expect("apply must emit RunLogRecorded");
        assert_eq!(apply_log.kind, RunKind::Apply);
        assert_eq!(apply_log.apply_mode.as_deref(), Some("live"));
        assert_eq!(apply_log.sources.len(), 1);
        assert_eq!(apply_log.sources[0].status, SourceRunStatus::Ok);
        assert_eq!(apply_log.sources[0].backend, "dnf5daemon");
        assert!(!apply_log.sources[0].fallback);
        assert_eq!(apply_log.sources[0].items, 1);
    }
