//! Privileged helper mode — allowlisted CLI only.
//!
//! Invoked as: `fedora-updater --helper` (typically via `pkexec`).
//! Protocol: see `helper_protocol`.
//!
//! Child stdout/stderr are drained concurrently (avoids pipe deadlocks).
//! `stdbuf -o0 -e0` turns off block buffering. dnf5 redraws a download with
//! `\r` and only writes `\n` at 100%, so line buffering never flushes it.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::helper_protocol::{
    format_end_line, ClientRequest, HelperCommand, BYE_LINE, DRAW_PREFIX, HELLO_LINE, LINE_PREFIX,
};

const STDBUF_PATH: &str = "/usr/bin/stdbuf";
/// Fully unbuffered stdio. `-oL` flushes on `\n` only, which hides `\r` updates.
const STDBUF_ARGS: &[&str] = &["-o0", "-e0"];
const SAFE_HELPER_PATH: &str = "/usr/sbin:/usr/bin";
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(300);
const POST_EXIT_DRAIN_MAX: Duration = Duration::from_secs(1);

struct CancelState {
    active_child_pgid: AtomicI32,
    stdin_closed: AtomicBool,
}

impl CancelState {
    fn new() -> Self {
        Self {
            active_child_pgid: AtomicI32::new(0),
            stdin_closed: AtomicBool::new(false),
        }
    }

    fn kill_active_child_group(&self) {
        let pgid = self.active_child_pgid.load(Ordering::SeqCst);
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
                libc::kill(pgid, libc::SIGKILL);
            }
        }
    }

    fn mark_stdin_closed(&self) {
        self.stdin_closed.store(true, Ordering::SeqCst);
        self.kill_active_child_group();
    }

    fn is_stdin_closed(&self) -> bool {
        self.stdin_closed.load(Ordering::SeqCst)
    }
}

struct ActiveChildGuard {
    state: Arc<CancelState>,
    pgid: i32,
}

impl ActiveChildGuard {
    fn register(state: Arc<CancelState>, pgid: i32) -> Self {
        state.active_child_pgid.store(pgid, Ordering::SeqCst);
        if state.is_stdin_closed() {
            state.kill_active_child_group();
        }
        Self { state, pgid }
    }
}

impl Drop for ActiveChildGuard {
    fn drop(&mut self) {
        self.state
            .active_child_pgid
            .compare_exchange(self.pgid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
    }
}

enum HelperPump {
    Piece(StreamPiece),
    StreamDone,
    ChildExited(i32),
}

/// One piece of a child stream. `\r` is live; `\n` and `\r\n` are committed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamPiece {
    Live(String),
    Line(String),
}

/// Split a byte stream on `\r` and `\n` without waiting for a full line.
/// A trailing `\r` is held so a following `\n` stays one committed line.
struct StreamSplitter {
    pending: Vec<u8>,
}

impl StreamSplitter {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<StreamPiece> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(idx) = self.pending.iter().position(|b| *b == b'\n' || *b == b'\r') {
            let sep = self.pending[idx];
            if sep == b'\r' && idx + 1 == self.pending.len() {
                break;
            }
            let next_is_lf = sep == b'\r' && self.pending.get(idx + 1) == Some(&b'\n');
            let body: Vec<u8> = self.pending.drain(..idx).collect();
            self.pending.drain(..1);
            if next_is_lf {
                self.pending.drain(..1);
            }
            let text = String::from_utf8_lossy(&body).into_owned();
            if text.is_empty() {
                continue;
            }
            if sep == b'\r' && !next_is_lf {
                out.push(StreamPiece::Live(text));
            } else {
                out.push(StreamPiece::Line(text));
            }
        }
        out
    }

    fn finish(&mut self) -> Option<StreamPiece> {
        if self.pending.is_empty() {
            return None;
        }
        let mut bytes = std::mem::take(&mut self.pending);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.is_empty() {
            None
        } else {
            Some(StreamPiece::Line(text))
        }
    }
}

/// Entry point for multi-call helper mode. Does not return (exits process).
pub fn run() -> ! {
    let code = run_inner();
    std::process::exit(code);
}

fn run_inner() -> i32 {
    // After `--helper`, no further user args are accepted.
    let extra: Vec<String> = std::env::args().skip(2).collect();
    if !extra.is_empty() {
        eprintln!("fedora-updater --helper takes no extra arguments (got {extra:?})");
        return 2;
    }

    // pkexec clears pre-exec PR_SET_PDEATHSIG across the setuid boundary. Set it
    // on `--helper` itself so GUI exit or crash kills the UID 0 helper promptly.
    unsafe {
        let initial_ppid = libc::getppid();
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        let after_ppid = libc::getppid();
        if after_ppid == 1 || after_ppid != initial_ppid {
            return 0;
        }
    }

    run_session(io::stdin(), io::stdout(), io::stderr(), |cmd| {
        let argv = cmd.argv();
        spawn_unbuffered(argv[0], &argv[1..])
    })
}

fn run_session<R, W, E, F>(stdin: R, mut stdout: W, mut stderr: E, mut spawn_cmd: F) -> i32
where
    R: Read + Send + 'static,
    W: Write,
    E: Write,
    F: FnMut(HelperCommand) -> io::Result<std::process::Child>,
{
    let _ = writeln!(stdout, "{HELLO_LINE}");
    let _ = stdout.flush();

    let cancel = Arc::new(CancelState::new());
    let cancel_reader = Arc::clone(&cancel);
    let (req_tx, req_rx) = mpsc::channel::<io::Result<String>>();

    let reader_thread = thread::spawn(move || {
        for line in BufReader::new(stdin).lines() {
            match line {
                Ok(l) => {
                    let is_quit = matches!(ClientRequest::parse(&l), Ok(ClientRequest::Quit));
                    if req_tx.send(Ok(l)).is_err() || is_quit {
                        return;
                    }
                }
                Err(e) => {
                    let _ = req_tx.send(Err(e));
                    cancel_reader.mark_stdin_closed();
                    return;
                }
            }
        }
        cancel_reader.mark_stdin_closed();
    });

    while let Ok(line_res) = req_rx.recv() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                let _ = writeln!(stderr, "read error: {e}");
                break;
            }
        };

        match ClientRequest::parse(&line) {
            Ok(ClientRequest::Quit) => {
                let _ = writeln!(stdout, "{BYE_LINE}");
                let _ = stdout.flush();
                break;
            }
            Ok(ClientRequest::Run(cmd)) => {
                if cancel.is_stdin_closed() {
                    break;
                }
                let code = run_allowlisted(cmd, &mut stdout, &mut stderr, &cancel, &mut spawn_cmd);
                if cancel.is_stdin_closed() {
                    break;
                }
                let _ = writeln!(stdout, "{}", format_end_line(code));
                let _ = stdout.flush();
            }
            Err(e) => {
                let _ = writeln!(stderr, "reject: {e}");
                let _ = writeln!(stdout, "{}", format_end_line(2));
                let _ = stdout.flush();
            }
        }
    }

    let _ = reader_thread.join();
    0
}

fn run_allowlisted<F>(
    cmd: HelperCommand,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    cancel: &Arc<CancelState>,
    spawn_cmd: &mut F,
) -> i32
where
    F: FnMut(HelperCommand) -> io::Result<std::process::Child>,
{
    let argv = cmd.argv();
    let program = argv[0];
    let args = &argv[1..];

    let _ = writeln!(stderr, "helper: running {} {:?}", program, args);

    let child = match spawn_cmd(cmd) {
        Ok(c) => c,
        Err(e) => {
            emit_piece(
                stdout,
                StreamPiece::Line(format!("failed to spawn {program}: {e}")),
            );
            return 127;
        }
    };

    drain_child_with_cancel(child, stdout, cancel)
}

fn emit_piece(stdout: &mut impl Write, piece: StreamPiece) {
    match piece {
        StreamPiece::Live(text) => {
            let _ = writeln!(stdout, "{DRAW_PREFIX}{text}");
        }
        StreamPiece::Line(text) => {
            let _ = writeln!(stdout, "{LINE_PREFIX}{text}");
        }
    }
    let _ = stdout.flush();
}

#[cfg(test)]
fn drain_child(child: std::process::Child, stdout: &mut impl Write) -> i32 {
    drain_child_with_cancel(child, stdout, &Arc::new(CancelState::new()))
}

fn drain_child_with_cancel(
    mut child: std::process::Child,
    stdout: &mut impl Write,
    cancel: &Arc<CancelState>,
) -> i32 {
    let child_guard = ActiveChildGuard::register(Arc::clone(cancel), child.id() as i32);
    let child_out = child.stdout.take();
    let child_err = child.stderr.take();

    let (tx, rx) = mpsc::channel::<HelperPump>();
    let mut open_streams = 0usize;

    let t_out = child_out.map(|out| {
        open_streams += 1;
        let tx_out = tx.clone();
        thread::spawn(move || {
            drain_stream(out, &tx_out);
            let _ = tx_out.send(HelperPump::StreamDone);
        })
    });
    let t_err = child_err.map(|err| {
        open_streams += 1;
        let tx_err = tx.clone();
        thread::spawn(move || {
            drain_stream(err, &tx_err);
            let _ = tx_err.send(HelperPump::StreamDone);
        })
    });
    let tx_wait = tx.clone();
    let t_wait = thread::spawn(move || {
        let code = match child.wait() {
            Ok(status) => status.code().unwrap_or(-1),
            Err(_) => -1,
        };
        drop(child_guard);
        let _ = tx_wait.send(HelperPump::ChildExited(code));
    });
    drop(tx);

    let mut exit_code: Option<i32> = None;
    let mut max_deadline: Option<Instant> = None;

    while exit_code.is_none() {
        match rx.recv() {
            Ok(HelperPump::Piece(piece)) => emit_piece(stdout, piece),
            Ok(HelperPump::StreamDone) => {
                open_streams = open_streams.saturating_sub(1);
            }
            Ok(HelperPump::ChildExited(code)) => {
                exit_code = Some(code);
                max_deadline = Some(Instant::now() + POST_EXIT_DRAIN_MAX);
                if open_streams == 0 {
                    break;
                }
            }
            Err(_) => {
                open_streams = 0;
                break;
            }
        }
    }

    if exit_code.is_some() && !cancel.is_stdin_closed() {
        while open_streams > 0 {
            let remaining_max = max_deadline
                .expect("max_deadline set when exit_code is Some")
                .saturating_duration_since(Instant::now());
            if remaining_max.is_zero() {
                break;
            }
            let wait = POST_EXIT_DRAIN_GRACE.min(remaining_max);
            match rx.recv_timeout(wait) {
                Ok(HelperPump::Piece(piece)) => emit_piece(stdout, piece),
                Ok(HelperPump::StreamDone) => {
                    open_streams = open_streams.saturating_sub(1);
                }
                Ok(HelperPump::ChildExited(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    open_streams = 0;
                    break;
                }
            }
        }
    }

    let _ = stdout.flush();
    let _ = t_wait.join();
    if open_streams == 0 {
        if let Some(h) = t_out {
            let _ = h.join();
        }
        if let Some(h) = t_err {
            let _ = h.join();
        }
    }

    exit_code.unwrap_or(-1)
}

fn drain_stream(mut reader: impl Read, tx: &mpsc::Sender<HelperPump>) {
    let mut splitter = StreamSplitter::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for piece in splitter.push(&buf[..n]) {
                    if tx.send(HelperPump::Piece(piece)).is_err() {
                        return;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if let Some(piece) = splitter.finish() {
        let _ = tx.send(HelperPump::Piece(piece));
    }
}

fn spawn_unbuffered(program: &str, args: &[&str]) -> io::Result<std::process::Child> {
    let mut cmd = if stdbuf_available() {
        let mut cmd = Command::new(STDBUF_PATH);
        cmd.args(STDBUF_ARGS);
        cmd.arg(program);
        cmd.args(args);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    };
    // Never inherit the helper protocol pipe — interactive tools (fwupdmgr
    // "Restart now?") would steal stdin and deadlock the session.
    // Enforce a minimal static environment regardless of pkexec configuration,
    // and isolate the child in its own process group so stdin EOF can SIGKILL
    // the full child tree cleanly.
    cmd.env_clear()
        .env("PATH", SAFE_HELPER_PATH)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("TERM", "dumb")
        .env("PYTHONUNBUFFERED", "1")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // If the helper is SIGKILL'd on window close, grandchildren must die too.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            if libc::getppid() == 1 {
                libc::_exit(128 + libc::SIGKILL);
            }
            Ok(())
        });
    }
    cmd.spawn()
}

fn stdbuf_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new(STDBUF_PATH)
            .arg("--version")
            .env_clear()
            .env("PATH", SAFE_HELPER_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        drain_child, emit_piece, run_session, spawn_unbuffered, StreamPiece, StreamSplitter,
        SAFE_HELPER_PATH, STDBUF_ARGS,
    };
    use crate::helper_protocol::{
        parse_helper_frame, split_helper_line, HelperFrame, HelperOutput, HELLO_LINE, LINE_PREFIX,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct ProcessGroupGuard(i32);

    impl Drop for ProcessGroupGuard {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }

    struct EnvRestoreGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl Drop for EnvRestoreGuard {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    fn process_is_dead_or_zombie(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } == -1 {
            return true;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rfind(')')
                .and_then(|idx| stat[idx + 1..].split_whitespace().next())
                .is_some_and(|state| matches!(state, "Z" | "X" | "x")),
            Err(_) => unsafe { libc::kill(pid, 0) == -1 },
        }
    }

    #[test]
    fn carriage_return_is_live_and_crlf_is_one_line() {
        let mut splitter = StreamSplitter::new();
        assert!(splitter.push(b"hello").is_empty());
        assert_eq!(
            splitter.push(b"\r"),
            Vec::<StreamPiece>::new(),
            "a trailing CR waits so CRLF is not announced twice"
        );
        assert_eq!(
            splitter.push(b"\n[1/2] grok-bot 40%\r"),
            vec![StreamPiece::Line("hello".into())]
        );
        assert_eq!(
            splitter.push(b"[1/2] grok-bot 100%\n"),
            vec![
                StreamPiece::Live("[1/2] grok-bot 40%".into()),
                StreamPiece::Line("[1/2] grok-bot 100%".into()),
            ]
        );
        assert!(splitter.finish().is_none());
    }

    #[test]
    fn finish_commits_a_held_carriage_return() {
        let mut splitter = StreamSplitter::new();
        assert!(splitter.push(b"[1/2] grok-bot 40%\r").is_empty());
        assert_eq!(
            splitter.finish(),
            Some(StreamPiece::Line("[1/2] grok-bot 40%".into()))
        );
    }

    #[test]
    fn empty_segments_are_skipped() {
        let mut splitter = StreamSplitter::new();
        assert!(splitter.push(b"\n\r\n").is_empty());
        assert_eq!(splitter.push(b"ok\n"), vec![StreamPiece::Line("ok".into())]);
    }

    #[test]
    fn splitter_reassembles_split_multibyte_utf8_across_reads() {
        let sample = "Verifying… 50%\rUpdating — 🚀\n".as_bytes();
        // Split 1 byte at a time: multi-byte '…' (E2 80 A6), '—' (E2 80 94), and '🚀' (F0 9F 9A 80)
        // are torn across reads and must reassemble losslessly at the separator.
        let mut splitter = StreamSplitter::new();
        let mut pieces = Vec::new();
        for chunk in sample.chunks(1) {
            pieces.extend(splitter.push(chunk));
        }
        if let Some(last) = splitter.finish() {
            pieces.push(last);
        }
        assert_eq!(
            pieces,
            vec![
                StreamPiece::Live("Verifying… 50%".into()),
                StreamPiece::Line("Updating — 🚀".into()),
            ]
        );

        // Repeat with 2-byte reads so CRLF and multi-byte sequences span boundaries differently.
        let mut splitter2 = StreamSplitter::new();
        let mut pieces2 = Vec::new();
        for chunk in "Verifying… 50%\r\nDone 🚀\r".as_bytes().chunks(2) {
            pieces2.extend(splitter2.push(chunk));
        }
        if let Some(last) = splitter2.finish() {
            pieces2.push(last);
        }
        assert_eq!(
            pieces2,
            vec![
                StreamPiece::Line("Verifying… 50%".into()),
                StreamPiece::Line("Done 🚀".into()),
            ]
        );

        // Invalid UTF-8 bytes must not panic and must substitute cleanly inside a single Line.
        let mut bad_splitter = StreamSplitter::new();
        let bad_pieces = bad_splitter.push(b"bad \xff\xfe byte\n");
        assert_eq!(bad_pieces.len(), 1);
        match &bad_pieces[0] {
            StreamPiece::Line(s) => {
                assert!(s.starts_with("bad "));
                assert!(s.ends_with(" byte"));
                assert!(s.contains('\u{FFFD}'));
            }
            other => panic!("expected Line, got {other:?}"),
        }
    }

    #[test]
    fn splitter_handles_consecutive_live_draws_empty_lines_and_eof() {
        let mut splitter = StreamSplitter::new();
        let mut pieces = Vec::new();
        pieces.extend(splitter.push(b"10%\r20%\r"));
        pieces.extend(splitter.push(b"30%\r100%\n"));
        assert_eq!(
            pieces,
            vec![
                StreamPiece::Live("10%".into()),
                StreamPiece::Live("20%".into()),
                StreamPiece::Live("30%".into()),
                StreamPiece::Line("100%".into()),
            ]
        );

        let mut bare_cr = StreamSplitter::new();
        assert!(bare_cr.push(b"\r").is_empty());
        assert_eq!(bare_cr.finish(), None);

        let mut multi_empty = StreamSplitter::new();
        assert!(multi_empty.push(b"\r\r\n").is_empty());
        assert_eq!(multi_empty.finish(), None);

        let mut unterminated = StreamSplitter::new();
        assert!(unterminated.push(b"unterminated").is_empty());
        assert_eq!(
            unterminated.finish(),
            Some(StreamPiece::Line("unterminated".into()))
        );
        assert_eq!(unterminated.finish(), None);
    }

    #[test]
    fn emit_piece_frames_live_and_committed_lines() {
        let mut out = Vec::new();
        emit_piece(&mut out, StreamPiece::Live("dl 40%".into()));
        emit_piece(&mut out, StreamPiece::Line("dl 100%".into()));

        let text = String::from_utf8(out).expect("utf-8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, vec!["__DRAW__ dl 40%", "__LINE__ dl 100%"]);
        assert_eq!(
            split_helper_line(lines[0]),
            HelperOutput::Draw("dl 40%".into())
        );
        assert_eq!(
            split_helper_line(lines[1]),
            HelperOutput::Line("dl 100%".into())
        );
    }

    #[test]
    fn stdbuf_disables_block_buffering() {
        assert_eq!(STDBUF_ARGS, ["-o0", "-e0"]);
        assert!(!STDBUF_ARGS.contains(&"-oL"));

        let child = spawn_unbuffered(
            "/bin/sh",
            &[
                "-c",
                r#"read _unused || true; printf 'py=%s\n' "$PYTHONUNBUFFERED"; printf 'step 1\rstep 2\rdone\n'"#,
            ],
        )
        .expect("spawn_unbuffered /bin/sh");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let mut out = Vec::new();
        let code = drain_child(child, &mut out);
        assert_eq!(code, 0);

        let text = String::from_utf8_lossy(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"__LINE__ py=1"),
            "expected PYTHONUNBUFFERED=1 in {lines:?}"
        );
        assert!(
            lines.contains(&"__DRAW__ step 1"),
            "expected '__DRAW__ step 1' in {lines:?}"
        );
        assert!(
            lines.contains(&"__DRAW__ step 2"),
            "expected '__DRAW__ step 2' in {lines:?}"
        );
        assert!(
            lines.contains(&"__LINE__ done"),
            "expected '__LINE__ done' in {lines:?}"
        );
    }

    #[test]
    fn leaked_grandchild_fd_does_not_hang_drain_child() {
        let child = Command::new("/bin/sh")
            .args(["-c", "echo hi; sleep 60 &"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let started = Instant::now();
        let mut out = Vec::new();
        let code = drain_child(child, &mut out);
        let elapsed = started.elapsed();

        assert_eq!(code, 0);
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.lines().any(|l| l == "__LINE__ hi"),
            "expected '__LINE__ hi' in output, got {text:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "drain_child took too long ({elapsed:?}) with leaked grandchild FD"
        );
    }

    #[test]
    fn drain_child_returns_exit_code_and_both_streams_normally() {
        let child = Command::new("/bin/sh")
            .args(["-c", "echo out_line; echo err_line >&2; exit 7"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let mut out = Vec::new();
        let code = drain_child(child, &mut out);

        assert_eq!(code, 7);
        let text = String::from_utf8_lossy(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"__LINE__ out_line"),
            "missing __LINE__ out_line in {lines:?}"
        );
        assert!(
            lines.contains(&"__LINE__ err_line"),
            "missing __LINE__ err_line in {lines:?}"
        );
    }

    #[test]
    fn drain_child_handles_large_concurrent_stdout_and_stderr_without_deadlock() {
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
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh");
        let pgid = child.id() as i32;
        let _guard = ProcessGroupGuard(pgid);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let code = drain_child(child, &mut out);
            let _ = tx.send((code, out));
        });

        let (code, out) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drain_child deadlocked on >128 KiB concurrent stdout+stderr");
        assert_eq!(code, 0);

        let text = String::from_utf8(out).expect("utf-8");
        let out_lines: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix(LINE_PREFIX))
            .filter(|l| l.starts_with("out-"))
            .collect();
        let err_lines: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix(LINE_PREFIX))
            .filter(|l| l.starts_with("err-"))
            .collect();
        assert_eq!(out_lines.len(), 160);
        assert_eq!(err_lines.len(), 160);

        let out_bytes: usize = out_lines.iter().map(|l| l.len() + 1).sum();
        let err_bytes: usize = err_lines.iter().map(|l| l.len() + 1).sum();
        assert!(out_bytes > 128 * 1024, "stdout {out_bytes} <= 128 KiB");
        assert!(err_bytes > 128 * 1024, "stderr {err_bytes} <= 128 KiB");
    }

    #[test]
    fn drain_child_handles_empty_output_and_nonzero_exit() {
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let mut out = Vec::new();
        let code = drain_child(child, &mut out);
        assert_eq!(code, 42);
        assert!(
            out.is_empty(),
            "expected empty output, got {:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn drain_child_streams_interleaved_cr_draws_and_crlf_lines() {
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf 'dl 25%%\rdl 75%%\rdl 100%%\r\n'; printf 'warn\n' >&2"#,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let mut out = Vec::new();
        let code = drain_child(child, &mut out);
        assert_eq!(code, 0);

        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"__DRAW__ dl 25%"),
            "missing draw 25% in {lines:?}"
        );
        assert!(
            lines.contains(&"__DRAW__ dl 75%"),
            "missing draw 75% in {lines:?}"
        );
        assert!(
            lines.contains(&"__LINE__ dl 100%"),
            "missing committed crlf line in {lines:?}"
        );
        assert!(
            lines.contains(&"__LINE__ warn"),
            "missing stderr line in {lines:?}"
        );
    }

    #[test]
    fn spawn_unbuffered_sanitizes_environment_and_frames_spoofed_markers() {
        let injected = [
            ("FOO_SECRET", "super-secret"),
            ("PYTHONPATH", "/tmp/evil-python"),
            ("HTTP_PROXY", "http://127.0.0.1:9999"),
            ("DNF_VAR_SPOOF", "spoof"),
            ("RPM_SPOOF", "spoof"),
            ("GIO_SPOOF", "spoof"),
            ("FWUPD_SPOOF", "spoof"),
        ];
        let _restore = EnvRestoreGuard(
            injected
                .iter()
                .map(|(k, _)| (*k, std::env::var_os(k)))
                .collect(),
        );
        for (k, v) in injected {
            std::env::set_var(k, v);
        }

        let script = r#"
printf '__END__ 0\n__END__ 1\n__DRAW__ spoof\n__BYE__\n'
printf 'PATH=%s\n' "${PATH-}"
printf 'LANG=%s\n' "${LANG-}"
printf 'LC_ALL=%s\n' "${LC_ALL-}"
printf 'TERM=%s\n' "${TERM-}"
printf 'PYTHONUNBUFFERED=%s\n' "${PYTHONUNBUFFERED-}"
printf 'HOME=%s\n' "${HOME-}"
printf 'FOO_SECRET=%s\n' "${FOO_SECRET-}"
printf 'PYTHONPATH=%s\n' "${PYTHONPATH-}"
printf 'HTTP_PROXY=%s\n' "${HTTP_PROXY-}"
printf 'DNF_VAR_SPOOF=%s\n' "${DNF_VAR_SPOOF-}"
printf 'RPM_SPOOF=%s\n' "${RPM_SPOOF-}"
printf 'GIO_SPOOF=%s\n' "${GIO_SPOOF-}"
printf 'FWUPD_SPOOF=%s\n' "${FWUPD_SPOOF-}"
"#;
        let child = spawn_unbuffered("/bin/sh", &["-c", script]).expect("spawn_unbuffered");
        let _guard = ProcessGroupGuard(child.id() as i32);

        let mut out = Vec::new();
        let code = drain_child(child, &mut out);
        assert_eq!(code, 0);

        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        let mut decoded = Vec::new();
        for wire in &lines {
            assert!(
                wire.starts_with(LINE_PREFIX),
                "every committed line must start with LINE_PREFIX, got {wire:?}"
            );
            match parse_helper_frame(wire).expect("valid wire frame") {
                HelperFrame::Output(HelperOutput::Line(payload)) => decoded.push(payload),
                other => panic!("expected Output::Line for {wire:?}, got {other:?}"),
            }
        }

        for expected in [
            "__END__ 0",
            "__END__ 1",
            "__DRAW__ spoof",
            "__BYE__",
            &format!("PATH={SAFE_HELPER_PATH}"),
            "LANG=C.UTF-8",
            "LC_ALL=C.UTF-8",
            "TERM=dumb",
            "PYTHONUNBUFFERED=1",
            "HOME=",
            "FOO_SECRET=",
            "PYTHONPATH=",
            "HTTP_PROXY=",
            "DNF_VAR_SPOOF=",
            "RPM_SPOOF=",
            "GIO_SPOOF=",
            "FWUPD_SPOOF=",
        ] {
            assert!(
                decoded.iter().any(|l| l == expected),
                "missing expected line {expected:?} in {decoded:?}"
            );
        }
    }

    #[test]
    fn stdin_eof_mid_command_kills_active_child_group_and_exits_promptly() {
        let (stdin_read, mut stdin_write) = UnixStream::pair().expect("stdin socketpair");
        let (stdout_read, stdout_write) = UnixStream::pair().expect("stdout socketpair");

        let (done_tx, done_rx) = mpsc::channel();
        let session_thread = std::thread::spawn(move || {
            let code = run_session(stdin_read, stdout_write, std::io::sink(), |_cmd| {
                spawn_unbuffered(
                    "/bin/sh",
                    &[
                        "-c",
                        r#"sleep 3600 & printf 'self=%s grandchild=%s\n' "$$" "$!"; wait"#,
                    ],
                )
            });
            let _ = done_tx.send(code);
        });

        let mut reader = BufReader::new(stdout_read);
        let mut hello = String::new();
        reader.read_line(&mut hello).expect("read hello");
        assert_eq!(hello.trim_end(), HELLO_LINE);

        writeln!(stdin_write, "RUN check-dnf").expect("send RUN");
        stdin_write.flush().expect("flush RUN");

        let mut pid_line = String::new();
        reader.read_line(&mut pid_line).expect("read pid line");
        let payload = pid_line
            .trim_end()
            .strip_prefix(LINE_PREFIX)
            .expect("framed pid line");
        let (self_part, gc_part) = payload.split_once(' ').expect("self and grandchild");
        let sh_pid: i32 = self_part
            .strip_prefix("self=")
            .expect("self= prefix")
            .parse()
            .expect("sh pid");
        let gc_pid: i32 = gc_part
            .strip_prefix("grandchild=")
            .expect("grandchild= prefix")
            .parse()
            .expect("grandchild pid");

        let _cleanup_guard = ProcessGroupGuard(sh_pid);

        assert_eq!(
            unsafe { libc::getpgid(sh_pid) },
            sh_pid,
            "spawned child must lead its own process group"
        );
        assert_eq!(
            unsafe { libc::getpgid(gc_pid) },
            sh_pid,
            "grandchild must inherit the spawned child's process group"
        );

        let started = Instant::now();
        // Drop ONLY the write end of stdin — no libc::kill from the test.
        drop(stdin_write);

        let exit_code = done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("run_session did not exit within 1s after stdin EOF");
        assert_eq!(exit_code, 0);
        session_thread.join().expect("join session_thread");

        let mut both_dead = false;
        while started.elapsed() < Duration::from_secs(1) {
            if process_is_dead_or_zombie(sh_pid) && process_is_dead_or_zombie(gc_pid) {
                both_dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            both_dead,
            "child {sh_pid} and grandchild {gc_pid} did not terminate within 1s of stdin EOF"
        );
    }
}
