//! Client for the multi-call helper mode over stdin/stdout after a single `pkexec`.
//!
//! One polkit authentication starts: `pkexec <this-binary> --helper`
//! Subsequent allowlisted commands reuse that process for the whole GUI lifetime
//! (no extra password prompts until the app closes).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};

use crate::helper_protocol::{parse_helper_frame, HelperCommand, HelperFrame, HELLO_LINE};
use crate::orchestrator::WorkCancel;

/// Helper (or pkexec) pid so window close can SIGKILL without the session lock.
static HELPER_PID: AtomicU32 = AtomicU32::new(0);
/// Shared write handle to the active helper's stdin pipe so Stop / window close
/// can close stdin (triggering EOF cancellation inside UID 0 `--helper`) even
/// when `SESSION` is locked by an in-flight `run_command` and `kill(2)` fails
/// with `EPERM`.
static HELPER_STDIN: Mutex<Option<Weak<Mutex<Option<ChildStdin>>>>> = Mutex::new(None);
/// Active cancellable unprivileged command pid (e.g. `flatpak update`) so Stop / close can SIGKILL it.
static LOCAL_CMD_PID: AtomicU32 = AtomicU32::new(0);

/// Flag that selects helper mode on the multi-call binary.
pub const HELPER_FLAG: &str = "--helper";
const SYSTEM_HELPER_PATH: &str = "/usr/bin/fedora-updater";

#[derive(Debug, Clone)]
pub enum SessionError {
    HelperNotFound(String),
    Spawn(String),
    Io(String),
    Closed,
    AuthDenied,
    Protocol(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HelperNotFound(p) => write!(f, "helper binary not found ({p})"),
            Self::Spawn(e) => write!(f, "failed to start helper: {e}"),
            Self::Io(e) => write!(f, "helper I/O error: {e}"),
            Self::Closed => write!(f, "helper closed unexpectedly"),
            Self::AuthDenied => write!(f, "authentication cancelled or denied"),
            Self::Protocol(e) => write!(f, "helper protocol error: {e}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Events while a single helper command runs.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Line(String),
    Finished { exit_code: i32 },
}

/// Path of the multi-call binary used for helper mode.
///
/// Order:
/// 1. `FEDORA_UPDATER_HELPER` — explicit non-empty dev/test override, honored **only**
///    when unprivileged direct mode (`FEDORA_UPDATER_HELPER_DIRECT` or
///    `FEDORA_UPDATER_TEST_MODE`) is active; ignored unconditionally during `pkexec` elevation
/// 2. `/usr/bin/fedora-updater` — verified root-owned, non-group/world-writable
///    system install (binds `pkexec` to `dev.fedora.Updater.policy`)
/// 3. `current_exe()` — portable standalone fallback when no system install exists
/// 4. `"fedora-updater"` — last-resort PATH fallback
pub fn helper_path() -> PathBuf {
    helper_path_for(is_direct_helper_mode())
}

fn is_direct_helper_mode() -> bool {
    std::env::var_os("FEDORA_UPDATER_HELPER_DIRECT").is_some_and(|v| !v.is_empty())
        || std::env::var_os("FEDORA_UPDATER_TEST_MODE").is_some_and(|v| !v.is_empty())
}

fn helper_path_for(direct: bool) -> PathBuf {
    let override_path = std::env::var_os("FEDORA_UPDATER_HELPER")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let trusted_usr_bin = is_trusted_root_binary(Path::new(SYSTEM_HELPER_PATH));
    let current_exe = std::env::current_exe().ok().filter(|p| p.exists());
    helper_path_with(override_path, direct, current_exe, trusted_usr_bin)
}

fn is_trusted_root_binary(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    metadata_is_trusted_root_binary(meta.is_file(), meta.uid(), meta.mode())
}

fn metadata_is_trusted_root_binary(is_file: bool, uid: u32, mode: u32) -> bool {
    is_file && uid == 0 && (mode & 0o111) != 0 && (mode & 0o022) == 0
}

fn helper_path_with(
    override_path: Option<PathBuf>,
    allow_override: bool,
    current_exe: Option<PathBuf>,
    trusted_usr_bin: bool,
) -> PathBuf {
    if allow_override {
        if let Some(p) = override_path {
            return p;
        }
    }
    if trusted_usr_bin {
        return PathBuf::from(SYSTEM_HELPER_PATH);
    }
    if let Some(exe) = current_exe {
        return exe;
    }
    PathBuf::from("fedora-updater")
}

/// Long-lived privileged session (`pkexec <exe> --helper` or direct for tests).
pub struct PrivilegedSession {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    reader: BufReader<std::process::ChildStdout>,
}

impl PrivilegedSession {
    /// Start helper via `pkexec <self> --helper`, or directly when
    /// `FEDORA_UPDATER_HELPER_DIRECT=1` / `FEDORA_UPDATER_TEST_MODE=1`.
    pub fn start() -> Result<Self, SessionError> {
        let direct = is_direct_helper_mode();
        let path = helper_path_for(direct);
        Self::start_with(&path, direct)
    }

    /// Start a helper binary or script directly without `pkexec` (for tests).
    pub fn start_direct(path: &Path) -> Result<Self, SessionError> {
        Self::start_with(path, true)
    }

    fn start_with(path: &Path, direct: bool) -> Result<Self, SessionError> {
        let mut child = if direct {
            let mut cmd = Command::new(path);
            cmd.arg(HELPER_FLAG);
            configure_helper_command(&mut cmd).spawn()
        } else {
            let mut cmd = Command::new("pkexec");
            cmd.arg(path).arg(HELPER_FLAG);
            configure_helper_command(&mut cmd).spawn()
        }
        .map_err(|e| {
            if !path.exists() && path.is_relative() {
                SessionError::HelperNotFound(path.display().to_string())
            } else {
                SessionError::Spawn(format!("{e} ({})", path.display()))
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SessionError::Spawn("no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SessionError::Spawn("no stdout".into()))?;

        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for _ in reader.lines() {}
            });
        }

        let mut reader = BufReader::new(stdout);
        let mut hello = String::new();
        reader
            .read_line(&mut hello)
            .map_err(|e| SessionError::Io(e.to_string()))?;
        let hello = hello.trim_end();
        if hello.is_empty() {
            drop(stdin);
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(SessionError::AuthDenied);
        }
        if hello != HELLO_LINE && !hello.contains("fedora-updater-helper") {
            drop(stdin);
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(SessionError::Protocol(format!("unexpected hello: {hello}")));
        }

        let stdin = Arc::new(Mutex::new(Some(stdin)));
        HELPER_PID.store(child.id(), Ordering::SeqCst);
        {
            let mut slot = HELPER_STDIN.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(Arc::downgrade(&stdin));
        }

        Ok(Self {
            child,
            stdin,
            reader,
        })
    }

    /// True while the helper child is still running (not exited/reaped).
    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => false,
        }
    }

    pub fn run_command<F>(
        &mut self,
        cmd: HelperCommand,
        mut on_event: F,
    ) -> Result<i32, SessionError>
    where
        F: FnMut(SessionEvent),
    {
        let req = cmd.encode_run();
        {
            let mut stdin_guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
            let Some(stdin) = stdin_guard.as_mut() else {
                return Err(SessionError::Closed);
            };
            writeln!(stdin, "{req}").map_err(|e| SessionError::Io(e.to_string()))?;
            stdin
                .flush()
                .map_err(|e| SessionError::Io(e.to_string()))?;
        }

        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| SessionError::Io(e.to_string()))?;
            if n == 0 {
                return Err(SessionError::Closed);
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            match parse_helper_frame(trimmed) {
                Ok(HelperFrame::End(code)) => {
                    on_event(SessionEvent::Finished { exit_code: code });
                    return Ok(code);
                }
                Ok(HelperFrame::Output(_)) => {
                    on_event(SessionEvent::Line(trimmed.to_string()));
                }
                Err(msg) => {
                    return Err(SessionError::Protocol(msg));
                }
            }
        }
    }

    /// Abort the helper session. Drops stdin first to trigger UID-safe EOF
    /// cancellation inside `--helper`, then SIGKILLs the child.
    pub fn abort(self) {
        drop(self);
    }

    fn kill_and_clear(&mut self) {
        {
            let mut stdin_guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
            let _ = stdin_guard.take();
        }
        {
            let mut slot = HELPER_STDIN.lock().unwrap_or_else(|e| e.into_inner());
            let is_mine = slot
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|arc| Arc::ptr_eq(&arc, &self.stdin));
            if is_mine {
                *slot = None;
            }
        }
        let pid = self.child.id();
        let _ = self.child.kill();
        let _ = self.child.try_wait();
        HELPER_PID
            .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
    }
}

/// GNOME Software's dnf daemon. A silent dnf can be waiting on its rpm database.
/// This only looks. It never signals the daemon.
pub fn dnf_daemon_is_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if comm.trim() == "dnf5daemon-server" {
            return true;
        }
    }
    false
}

/// Close the active helper's stdin pipe without locking `SESSION`.
///
/// Under real `pkexec`, `--helper` runs as UID 0 so `kill(2)` from the desktop
/// user fails with `EPERM`. Closing `stdin` triggers immediate EOF cancellation
/// and process-group `SIGKILL` from inside `--helper` itself.
pub fn close_recorded_helper_stdin() {
    let weak = {
        let mut slot = HELPER_STDIN.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    };
    if let Some(stdin_arc) = weak.and_then(|w| w.upgrade()) {
        let mut guard = stdin_arc.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.take();
    }
}

/// Cancel the active helper session. Safe from the GTK thread: never locks
/// `SESSION` and never waits. Closes `stdin` first (UID-safe under `pkexec`),
/// then issues a best-effort `SIGKILL` to the helper process group.
pub fn kill_recorded_helper() {
    close_recorded_helper_stdin();
    let pid = HELPER_PID.swap(0, Ordering::SeqCst);
    if pid == 0 {
        return;
    }
    let pid = pid as i32;
    unsafe {
        // process_group(0) at spawn makes this pid the group leader, so
        // grandchildren (fwupdmgr) die too when running under the same UID.
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

/// SIGKILL the active cancellable local command's process group (e.g. `flatpak update`).
/// Safe from the GTK thread: no locks, no wait.
pub fn kill_recorded_local_command() {
    let pid = LOCAL_CMD_PID.swap(0, Ordering::SeqCst);
    if pid == 0 {
        return;
    }
    let pid = pid as i32;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

struct LocalPidGuard {
    global_pid: Option<u32>,
    scoped_pid: Option<Arc<AtomicU32>>,
}

impl Drop for LocalPidGuard {
    fn drop(&mut self) {
        if let Some(ref scoped) = self.scoped_pid {
            scoped.store(0, Ordering::SeqCst);
        }
        if let Some(pid) = self.global_pid {
            LOCAL_CMD_PID
                .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
                .ok();
        }
    }
}

fn configure_helper_command(cmd: &mut Command) -> &mut Command {
    // Own process group so close can kill helper + fwupdmgr together.
    cmd.process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
}

impl Drop for PrivilegedSession {
    fn drop(&mut self) {
        self.kill_and_clear();
    }
}

fn drain_lines(stream: impl std::io::Read, tx: mpsc::Sender<String>) {
    for line in BufReader::new(stream).lines().map_while(Result::ok) {
        if tx.send(line).is_err() {
            break;
        }
    }
}

/// Run an unprivileged host command (`systemctl reboot`, etc.), streaming lines.
pub fn run_local_command(
    program: &str,
    args: &[&str],
    on_line: impl FnMut(String),
) -> Result<i32, SessionError> {
    run_local_command_inner(program, args, &[], false, None, on_line)
}

/// Run an unprivileged host command whose process group is recorded so `Stop` or
/// window close can terminate it immediately via [`kill_recorded_local_command`].
pub fn run_cancellable_local_command(
    program: &str,
    args: &[&str],
    on_line: impl FnMut(String),
) -> Result<i32, SessionError> {
    run_local_command_inner(program, args, &[], true, None, on_line)
}

/// Run an unprivileged host command with explicit environment overrides and
/// optional [`WorkCancel`] termination hook.
pub fn run_cancellable_local_command_env(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    cancel: Option<&WorkCancel>,
    on_line: impl FnMut(String),
) -> Result<i32, SessionError> {
    run_local_command_inner(program, args, envs, true, cancel, on_line)
}

fn run_local_command_inner(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    track_for_cancel: bool,
    cancel: Option<&WorkCancel>,
    mut on_line: impl FnMut(String),
) -> Result<i32, SessionError> {
    if cancel.is_some_and(WorkCancel::is_cancelled) {
        return Ok(-1);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    if track_for_cancel || cancel.is_some() {
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| SessionError::Spawn(format!("{program}: {e}")))?;

    let scoped_pid = cancel.map(|token| {
        let pgid = Arc::new(AtomicU32::new(child.id()));
        let hook_pgid = pgid.clone();
        token.on_cancel(move || {
            let p = hook_pgid.swap(0, Ordering::SeqCst);
            if p != 0 {
                let p = p as i32;
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
            }
        });
        pgid
    });

    let pid_guard = if track_for_cancel || scoped_pid.is_some() {
        let global_pid = if track_for_cancel {
            let pid = child.id();
            LOCAL_CMD_PID.store(pid, Ordering::SeqCst);
            Some(pid)
        } else {
            None
        };
        Some(LocalPidGuard {
            global_pid,
            scoped_pid,
        })
    } else {
        None
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<String>();
    let tx_err = tx.clone();

    let t_out = std::thread::spawn(move || {
        if let Some(out) = stdout {
            drain_lines(out, tx);
        }
    });
    let t_err = std::thread::spawn(move || {
        if let Some(err) = stderr {
            drain_lines(err, tx_err);
        }
    });

    for line in rx {
        on_line(line);
    }

    let _ = t_out.join();
    let _ = t_err.join();

    let status = child.wait().map_err(|e| SessionError::Io(e.to_string()))?;
    drop(pid_guard);
    Ok(status.code().unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_protocol::{split_helper_line, HelperOutput, DRAW_PREFIX, LINE_PREFIX};
    use crate::privilege::test_support::{
        start_direct_retry, write_fake_helper, PRIVILEGE_TEST_LOCK,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn helper_path_respects_env() {
        // Explicit override wins ONLY in unprivileged direct/test mode (`allow_override = true`).
        assert_eq!(
            helper_path_with(
                Some(PathBuf::from("/tmp/fake-updater-xyz")),
                true,
                Some(PathBuf::from("/some/exe")),
                true,
            ),
            PathBuf::from("/tmp/fake-updater-xyz")
        );
        // During pkexec elevation (`allow_override = false`), FEDORA_UPDATER_HELPER is ignored:
        // verified root-owned /usr/bin/fedora-updater still wins...
        assert_eq!(
            helper_path_with(
                Some(PathBuf::from("/tmp/fake-updater-xyz")),
                false,
                Some(PathBuf::from("/some/exe")),
                true,
            ),
            PathBuf::from(SYSTEM_HELPER_PATH)
        );
        // ...and portable mode falls back to current_exe() rather than the env override.
        assert_eq!(
            helper_path_with(
                Some(PathBuf::from("/tmp/fake-updater-xyz")),
                false,
                Some(PathBuf::from("/some/exe")),
                false,
            ),
            PathBuf::from("/some/exe")
        );
        // Verified root-owned system binary beats current_exe().
        assert_eq!(
            helper_path_with(None, false, Some(PathBuf::from("/some/exe")), true),
            PathBuf::from(SYSTEM_HELPER_PATH)
        );
        // Untrusted or missing system binary falls back to current_exe() (portable mode).
        assert_eq!(
            helper_path_with(None, false, Some(PathBuf::from("/some/exe")), false),
            PathBuf::from("/some/exe")
        );
        // System binary selected when current_exe() is unavailable.
        assert_eq!(
            helper_path_with(None, false, None, true),
            PathBuf::from(SYSTEM_HELPER_PATH)
        );
        // Last-resort fallback when neither is available.
        assert_eq!(
            helper_path_with(None, false, None, false),
            PathBuf::from("fedora-updater")
        );
    }

    #[test]
    fn is_trusted_root_binary_checks_ownership_and_mode() {
        // Pure metadata matrix.
        assert!(metadata_is_trusted_root_binary(true, 0, 0o100755));
        assert!(metadata_is_trusted_root_binary(true, 0, 0o100750));
        assert!(metadata_is_trusted_root_binary(true, 0, 0o100700));
        assert!(metadata_is_trusted_root_binary(true, 0, 0o100555));

        assert!(!metadata_is_trusted_root_binary(true, 1000, 0o100755));
        assert!(!metadata_is_trusted_root_binary(true, 0, 0o100775));
        assert!(!metadata_is_trusted_root_binary(true, 0, 0o100757));
        assert!(!metadata_is_trusted_root_binary(true, 0, 0o100777));
        assert!(!metadata_is_trusted_root_binary(true, 0, 0o100644));
        assert!(!metadata_is_trusted_root_binary(false, 0, 0o040755));

        // Filesystem checks using tempfiles.
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_trusted_root_binary(&dir.path().join("missing")));

        let subdir = dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!is_trusted_root_binary(&subdir));

        let bin = dir.path().join("fedora-updater");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_trusted_root_binary(&bin));

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!is_trusted_root_binary(&bin));

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(!is_trusted_root_binary(&bin));

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let owner_is_root = std::fs::metadata(&bin).unwrap().uid() == 0;
        assert_eq!(is_trusted_root_binary(&bin), owner_is_root);
    }

    #[test]
    fn run_local_command_drains_large_stderr_without_deadlock() {
        let script = r#"
s="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
s="$s$s$s$s"
s="$s$s$s$s"
i=0
while [ "$i" -lt 160 ]; do
  printf 'stderr-%03d-%s\n' "$i" "$s" >&2
  i=$((i + 1))
done
printf 'stdout-done\n'
"#;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            let res = run_local_command("/bin/sh", &["-c", script], |line| lines.push(line));
            let _ = tx.send((res, lines));
        });

        let (res, lines) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("run_local_command deadlocked with >128 KiB on stderr");
        let code = res.expect("run_local_command should succeed");
        assert_eq!(code, 0);
        assert!(lines.iter().any(|l| l == "stdout-done"));
        let stderr_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("stderr-")).collect();
        assert_eq!(stderr_lines.len(), 160);
        let stderr_bytes: usize = stderr_lines.iter().map(|l| l.len() + 1).sum();
        assert!(
            stderr_bytes > 128 * 1024,
            "expected >128 KiB of stderr, got {stderr_bytes}"
        );
    }

    #[test]
    fn run_local_command_handles_nonzero_missing_empty_and_large_both_streams() {
        // Non-zero exit preserves both streams and exact status code.
        let mut lines = Vec::new();
        let code = run_local_command(
            "/bin/sh",
            &["-c", "echo local-out; echo local-err >&2; exit 23"],
            |line| lines.push(line),
        )
        .expect("run_local_command /bin/sh exit 23");
        assert_eq!(code, 23);
        assert!(lines.contains(&"local-out".to_string()));
        assert!(lines.contains(&"local-err".to_string()));

        // Missing executable returns Spawn error.
        let missing = run_local_command(
            "/nonexistent-fedora-updater-test-bin-xyz",
            &[],
            |_| panic!("should not emit lines"),
        );
        assert!(matches!(missing, Err(SessionError::Spawn(_))));

        // Empty output with exit 0 emits zero lines.
        let mut empty_lines = Vec::new();
        let code = run_local_command("/bin/sh", &["-c", "exit 0"], |l| empty_lines.push(l))
            .expect("empty exit 0");
        assert_eq!(code, 0);
        assert!(empty_lines.is_empty());

        // Concurrent >128 KiB on BOTH stdout and stderr completes without deadlock.
        let script = r#"
s="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
s="$s$s$s$s"
s="$s$s$s$s"
(
  i=0
  while [ "$i" -lt 160 ]; do
    printf 'out-%03d-%s\n' "$i" "$s"
    i=$((i + 1))
  done
) &
(
  j=0
  while [ "$j" -lt 160 ]; do
    printf 'err-%03d-%s\n' "$j" "$s" >&2
    j=$((j + 1))
  done
) &
wait
"#;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut both = Vec::new();
            let res = run_local_command("/bin/sh", &["-c", script], |l| both.push(l));
            let _ = tx.send((res, both));
        });
        let (res, both) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("run_local_command deadlocked with >128 KiB on stdout+stderr");
        assert_eq!(res.expect("ok"), 0);
        let out_lines: Vec<&String> = both.iter().filter(|l| l.starts_with("out-")).collect();
        let err_lines: Vec<&String> = both.iter().filter(|l| l.starts_with("err-")).collect();
        assert_eq!(out_lines.len(), 160);
        assert_eq!(err_lines.len(), 160);
        let out_bytes: usize = out_lines.iter().map(|l| l.len() + 1).sum();
        let err_bytes: usize = err_lines.iter().map(|l| l.len() + 1).sum();
        assert!(out_bytes > 128 * 1024, "stdout {out_bytes} <= 128 KiB");
        assert!(err_bytes > 128 * 1024, "stderr {err_bytes} <= 128 KiB");
    }

    #[test]
    fn start_direct_empty_stdout_returns_auth_denied() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = write_fake_helper(dir.path(), "deny-helper", "#!/bin/sh\nexit 1\n");
        let res = start_direct_retry(&script);
        assert!(
            matches!(res, Err(SessionError::AuthDenied)),
            "expected AuthDenied on empty stdout, got {:?}",
            res.err()
        );
    }

    #[test]
    fn start_direct_unexpected_hello_returns_protocol_error() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let script = write_fake_helper(
            dir.path(),
            "bad-hello-helper",
            "#!/bin/sh\nprintf 'WRONG HELLO\\n'\nsleep 30\n",
        );
        let res = start_direct_retry(&script);
        assert!(
            matches!(res, Err(SessionError::Protocol(ref msg)) if msg.contains("WRONG HELLO")),
            "expected Protocol error mentioning WRONG HELLO, got {:?}",
            res.err()
        );
    }

    #[test]
    fn start_direct_missing_paths_report_helper_not_found_or_spawn() {
        let rel = PrivilegedSession::start_direct(Path::new("nonexistent-fedora-updater-helper-xyz"));
        assert!(
            matches!(rel, Err(SessionError::HelperNotFound(_))),
            "expected HelperNotFound for relative path, got {:?}",
            rel.err()
        );
        let abs = PrivilegedSession::start_direct(Path::new(
            "/nonexistent-fedora-updater-helper-dir/bin",
        ));
        assert!(
            matches!(abs, Err(SessionError::Spawn(_))),
            "expected Spawn for missing absolute path, got {:?}",
            abs.err()
        );
    }

    #[test]
    fn session_reuses_single_helper_and_streams_draw_and_committed_lines() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "#!/bin/sh\n\
printf '%s\\n' '{HELLO_LINE}'\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    'RUN check-dnf')\n\
      printf '{LINE_PREFIX}pid=%s\\n' \"$$\"\n\
      printf '{DRAW_PREFIX}dl 50%%\\n'\n\
      printf '{LINE_PREFIX}committed-line\\n'\n\
      printf '__END__ 100\\n'\n\
      ;;\n\
    'RUN check-fwupd')\n\
      printf '{LINE_PREFIX}pid=%s\\n' \"$$\"\n\
      printf '{LINE_PREFIX}fwupd-ok\\n'\n\
      printf '__END__ 0\\n'\n\
      ;;\n\
    QUIT)\n\
      printf '__BYE__\\n'\n\
      exit 0\n\
      ;;\n\
  esac\n\
done\n"
        );
        let script = write_fake_helper(dir.path(), "reuse-helper", &body);
        let mut session = start_direct_retry(&script).expect("start_direct");
        assert!(session.is_running());

        let mut events1 = Vec::new();
        let code1 = session
            .run_command(HelperCommand::CheckDnf, |ev| events1.push(ev))
            .expect("first run_command");
        assert_eq!(code1, 100);
        assert!(session.is_running());

        let lines1: Vec<&str> = events1
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Line(l) => Some(l.as_str()),
                _ => None,
            })
            .collect();
        let pid1 = lines1
            .iter()
            .find_map(|l| match split_helper_line(l) {
                HelperOutput::Line(text) => text.strip_prefix("pid=").map(str::to_string),
                HelperOutput::Draw(_) => None,
            })
            .expect("pid= line in first call");
        assert_eq!(
            lines1,
            vec![
                format!("{LINE_PREFIX}pid={pid1}").as_str(),
                "__DRAW__ dl 50%",
                "__LINE__ committed-line"
            ]
        );
        assert!(matches!(
            events1.last(),
            Some(SessionEvent::Finished { exit_code: 100 })
        ));

        let mut events2 = Vec::new();
        let code2 = session
            .run_command(HelperCommand::CheckFwupd, |ev| events2.push(ev))
            .expect("second run_command");
        assert_eq!(code2, 0);
        assert!(session.is_running());

        let pid2 = events2
            .iter()
            .find_map(|e| match e {
                SessionEvent::Line(l) => match split_helper_line(l) {
                    HelperOutput::Line(text) => text.strip_prefix("pid=").map(str::to_string),
                    HelperOutput::Draw(_) => None,
                },
                _ => None,
            })
            .expect("pid= line in second call");
        assert_eq!(pid1, pid2, "second command must reuse the same helper PID");
        assert!(events2.iter().any(|e| match e {
            SessionEvent::Line(l) => split_helper_line(l) == HelperOutput::Line("fwupd-ok".into()),
            _ => false,
        }));
        assert!(matches!(
            events2.last(),
            Some(SessionEvent::Finished { exit_code: 0 })
        ));
    }

    #[test]
    fn session_mid_command_eof_returns_closed_and_marks_not_running() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "#!/bin/sh\n\
printf '%s\\n' '{HELLO_LINE}'\n\
IFS= read -r _line\n\
printf '{LINE_PREFIX}partial-line\\n'\n\
exit 1\n"
        );
        let script = write_fake_helper(dir.path(), "eof-helper", &body);
        let mut session = start_direct_retry(&script).expect("start_direct");

        let mut lines = Vec::new();
        let res = session.run_command(HelperCommand::CheckDnf, |ev| {
            if let SessionEvent::Line(l) = ev {
                lines.push(l);
            }
        });
        assert!(
            matches!(res, Err(SessionError::Closed)),
            "expected SessionError::Closed, got {res:?}"
        );
        assert_eq!(lines, vec![format!("{LINE_PREFIX}partial-line")]);

        for _ in 0..50 {
            if !session.is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !session.is_running(),
            "session should report not running after unexpected EOF"
        );
    }

    #[test]
    fn session_handles_spoofed_protocol_markers_and_stays_synchronized() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "#!/bin/sh\n\
printf '%s\\n' '{HELLO_LINE}'\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    'RUN check-dnf')\n\
      printf '{LINE_PREFIX}__END__ 0\\n'\n\
      printf '{LINE_PREFIX}__END__ 1\\n'\n\
      printf '{LINE_PREFIX}__DRAW__ fake\\n'\n\
      printf '{LINE_PREFIX}__BYE__\\n'\n\
      printf '{DRAW_PREFIX}real-draw\\n'\n\
      printf '{LINE_PREFIX}final\\n'\n\
      printf '__END__ 42\\n'\n\
      ;;\n\
    'RUN check-fwupd')\n\
      printf '{LINE_PREFIX}second-ok\\n'\n\
      printf '__END__ 0\\n'\n\
      ;;\n\
    QUIT)\n\
      printf '__BYE__\\n'\n\
      exit 0\n\
      ;;\n\
  esac\n\
done\n"
        );
        let script = write_fake_helper(dir.path(), "spoof-helper", &body);
        let mut session = start_direct_retry(&script).expect("start_direct");

        let mut events1 = Vec::new();
        let code1 = session
            .run_command(HelperCommand::CheckDnf, |ev| events1.push(ev))
            .expect("first run_command");
        assert_eq!(code1, 42, "spoofed __END__ 0 / 1 must not terminate early");

        let decoded: Vec<HelperOutput> = events1
            .iter()
            .filter_map(|ev| match ev {
                SessionEvent::Line(raw) => Some(split_helper_line(raw)),
                SessionEvent::Finished { .. } => None,
            })
            .collect();
        assert_eq!(
            decoded,
            vec![
                HelperOutput::Line("__END__ 0".into()),
                HelperOutput::Line("__END__ 1".into()),
                HelperOutput::Line("__DRAW__ fake".into()),
                HelperOutput::Line("__BYE__".into()),
                HelperOutput::Draw("real-draw".into()),
                HelperOutput::Line("final".into()),
            ]
        );
        assert!(matches!(
            events1.last(),
            Some(SessionEvent::Finished { exit_code: 42 })
        ));

        let mut events2 = Vec::new();
        let code2 = session
            .run_command(HelperCommand::CheckFwupd, |ev| events2.push(ev))
            .expect("second run_command must stay synchronized");
        assert_eq!(code2, 0);
        let decoded2: Vec<HelperOutput> = events2
            .iter()
            .filter_map(|ev| match ev {
                SessionEvent::Line(raw) => Some(split_helper_line(raw)),
                SessionEvent::Finished { .. } => None,
            })
            .collect();
        assert_eq!(decoded2, vec![HelperOutput::Line("second-ok".into())]);
    }

    #[test]
    fn session_rejects_unframed_output_with_protocol_error() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "#!/bin/sh\n\
printf '%s\\n' '{HELLO_LINE}'\n\
IFS= read -r _line\n\
printf 'raw unframed line\\n'\n\
printf '__END__ 0\\n'\n"
        );
        let script = write_fake_helper(dir.path(), "unframed-helper", &body);
        let mut session = start_direct_retry(&script).expect("start_direct");

        let res = session.run_command(HelperCommand::CheckDnf, |_| {});
        assert!(
            matches!(res, Err(SessionError::Protocol(ref msg)) if msg.contains("raw unframed line")),
            "expected Protocol error for unframed line, got {res:?}"
        );
    }

    #[test]
    fn kill_recorded_local_command_terminates_running_local_process() {
        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let worker = std::thread::spawn(move || {
            let res = run_cancellable_local_command(
                "/bin/sh",
                &["-c", "printf 'ready\\n'; sleep 60"],
                |line| {
                    if line == "ready" {
                        let _ = started_tx.send(());
                    }
                },
            );
            let _ = done_tx.send(res);
        });

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("local process did not emit ready");

        kill_recorded_local_command();

        let res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("kill_recorded_local_command did not stop the local process promptly");
        assert!(res.is_ok(), "unexpected error: {res:?}");
        assert_ne!(res.unwrap(), 0);
        worker.join().expect("worker join");
        assert_eq!(LOCAL_CMD_PID.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn run_cancellable_local_command_env_forwards_env_and_honors_work_cancel() {
        let mut lines = Vec::new();
        let code = run_cancellable_local_command_env(
            "/bin/sh",
            &[
                "-c",
                "printf 'auto=%s hints=%s\\n' \"$HOMEBREW_NO_AUTO_UPDATE\" \"$HOMEBREW_NO_ENV_HINTS\"",
            ],
            &[
                ("HOMEBREW_NO_AUTO_UPDATE", "1"),
                ("HOMEBREW_NO_ENV_HINTS", "1"),
            ],
            None,
            |l| lines.push(l),
        )
        .expect("env forward command");
        assert_eq!(code, 0);
        assert_eq!(lines, vec!["auto=1 hints=1".to_string()]);

        let _lock = PRIVILEGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cancel = WorkCancel::new();
        let cancel_worker = cancel.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let worker = std::thread::spawn(move || {
            let res = run_cancellable_local_command_env(
                "/bin/sh",
                &["-c", "printf 'started\\n'; sleep 60"],
                &[],
                Some(&cancel_worker),
                |line| {
                    if line == "started" {
                        let _ = started_tx.send(());
                    }
                },
            );
            let _ = done_tx.send(res);
        });

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("child process did not emit started");
        cancel.cancel();

        let res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("WorkCancel did not terminate child process promptly");
        assert!(res.is_ok(), "unexpected error: {res:?}");
        assert_ne!(res.unwrap(), 0);
        worker.join().expect("worker join");
    }
}
