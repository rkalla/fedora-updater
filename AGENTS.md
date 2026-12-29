# AGENTS.md — Fedora Updater

Guidance for coding agents working in this repository.

## Codebase Ownership & Design

- **Act as a long-term maintainer, not a one-off patch writer.** Prefer clean, unified designs over bolting onto awkward structure or duplicating logic.
- **Refactor in path:** When touching an area with duplicated code, bloated functions, or tangled abstractions, consolidate and clean it up as part of the change rather than adding another copy-pasted branch.
- **Push back on poor fit:** If a requested change conflicts with the architecture or would accumulate avoidable debt, say so and propose a cleaner design before writing code.
- **Preserve behavior:** Never silently alter user-facing behavior, CLI/IPC contracts, or privilege/security boundaries unless explicitly requested. If a cleaner design requires a behavior change, propose it and wait for confirmation.
- **Match scope to the task:** Reshape module boundaries freely for broad refactors; keep bug-fix cleanup scoped to the code directly involved and call out larger structural ideas as follow-ups.

## Architecture Overview

Single multi-call Rust binary (`fedora-updater` GNOME/GTK4/Libadwaita GUI and `fedora-updater --helper` pkexec fallback helper) backed by the `fedora_updater` library crate (`src/lib.rs`).

- **State, telemetry & presentation (pure/testable):**
  - `src/model.rs` — domain types, `ApplyRequest` / `ApplyScope`, update items, history, metrics.
  - `src/state.rs` — pure state machine (`AppState`, `Event`, `Phase`, fail-closed `reduce`).
  - `src/presenter.rs` — view-model projection from `AppState` to UI state.
  - `src/console.rs` — streaming console output buffer and deltas.
  - `src/run_log.rs` — bounded run-history telemetry and retention (`$XDG_STATE_HOME/fedora-updater/runs.jsonl`).
- **Execution & backends:**
  - `src/orchestrator/` — check/apply/history/cleanup workflow submodules (`mod.rs`, `apply.rs`, `check.rs`, `config.rs`, `lifecycle.rs`, `runtime.rs`, `tests.rs`; `OrchestratorRuntime`).
  - `src/release_upgrade.rs` — Fedora release-upgrade flow.
  - `src/backend/` — per-source backends declared in `src/backend/mod.rs` (`dnf_dbus.rs` / `dnf.rs`, Atomic `rpm_ostree.rs`, `flatpak.rs` via runtime `dlopen` of `libflatpak.so.0`, `fwupd_dbus.rs` / `fwupd.rs`, `logind.rs` live shutdown-inhibitor monitoring, `gnome_extensions.rs`, `brew.rs`, `rustup.rs`, `mise.rs`, opt-in `containers.rs` / `hooks.rs`, and `cleanup.rs`).
- **Privilege boundary (`SECURITY.md`):**
  - `src/helper_protocol.rs` — wire protocol (`__LINE__ ` / `__DRAW__ ` framing) and strict hardcoded command allowlist (`HelperCommand::argv()`).
  - `src/helper_mode.rs` — `--helper` entrypoint executed under `pkexec` (`env_clear()`, minimal fixed env, `stdin`-EOF process-group cancellation).
  - `src/privilege/` — `mod.rs` / `session.rs` / `pool.rs` managing helper sessions (preferring root-owned `/usr/bin/fedora-updater --helper` under `pkexec`; `FEDORA_UPDATER_HELPER` restricted strictly to non-`pkexec` direct sessions).
- **GTK4 / Libadwaita UI:**
  - `src/ui/` — GTK4/Libadwaita UI modules declared in `src/ui/mod.rs`, driven by `window.blp`, `window/` controller submodules (`mod.rs`, `widgets.rs`, `dispatch.rs`, `render.rs`, `monitors.rs`, `tests.rs`), `prefs.rs` XDG JSON persistence, and `preview.rs` offline preview presets.
  - `src/style.css` — Libadwaita stylesheet.
- **Repo skills:** `.agents/skills/release/SKILL.md` — progressive-disclosure runbook for version bumps, RPM/tarball packaging, and `v*` release tags.

## Non-Negotiable Invariants

1. **Zero-password D-Bus checks & history:** `dnf5daemon-server` sessions in `src/backend/dnf_dbus.rs` must call `SessionManager.open_session` with an empty option map (`{}`) so `org.rpm.dnf.v0.base.Config.override` (`auth_admin`) never triggers a Polkit prompt during discovery or history queries.
2. **Strict `--helper` isolation, fail-closed CLI fallback & unprivileged user-space boundary:** `HelperCommand::argv()` in `src/helper_protocol.rs` must permit only fixed, hardcoded `/usr/bin/dnf` and `/usr/bin/fwupdmgr` argument lists, with `env_clear()`, framed output, zero environment overrides inside `--helper`, and fail-closed refusal of partial selections or `DownloadOnly`/`OfflineOnReboot` escalation on CLI fallback (`SECURITY.md`). `rpm-ostree`, Flatpak, GNOME Extensions, Homebrew, `rustup`, `mise`, rootless containers (`distrobox`, `toolbx`), and Custom User Hooks (`sh -c`) must execute strictly as the unprivileged user and **never** route through `--helper` or `pkexec`.
3. **Single portable binary, lean runtime & XDG persistence:** Do not add `tokio` to `Cargo.toml` (use GLib/GTK main-loop channels, `async-channel`, blocking OS threads, and `zbus` blocking proxies). Keep UI preferences in `$XDG_CONFIG_HOME/fedora-updater/ui.json` and bounded run history in `$XDG_STATE_HOME/fedora-updater/runs.jsonl` (no GSettings schemas). Keep `libflatpak.so.0` dynamically loaded at runtime.
4. **Offline deterministic tests:** `cargo test` must remain 100% offline using `tests/fixtures/` and test harnesses. Annotate any live-host D-Bus/DNF/libflatpak-ABI test with `#[ignore]`.
5. **80/20 developer toolchain vs. Custom Hook boundary:** Built-in developer toolchain backends require an isolated, unprivileged manager with a fast, read-only check query producing exact per-item `old -> new` diffs and selective apply (`rustup`, `mise`). Everything else (`uv`, `pipx`, `cargo-update`, `npm -g`, `nvm`/`fnm`, `pyenv`, `sdkman`, `conda`, etc.) belongs in opt-in, strictly unprivileged `CustomHook` entries (assisted by static `HOOK_TEMPLATES` form presets in Preferences) rather than hardcoded CLI output parsers or DSLs.

## Verification

Before committing code changes, run the relevant checks (all five for full code changes; skip unaffected build/test steps for docs-only edits):

```bash
cargo fmt --all -- --check                # consistent rustfmt formatting
cargo test                                # fast offline unit/state/functional/pipe tests
./scripts/test-ui-headless.sh             # headless GTK4/Libadwaita UI E2E tests
cargo clippy --all-targets -- -D warnings # strict lints, zero warnings
./build                                   # stripped LTO release binary -> ./bin/fedora-updater
```

For UI iteration without live updates, use `FEDORA_UPDATER_PREVIEW=<preset> ./bin/fedora-updater` (see `src/ui/preview.rs`) and optional `FEDORA_UPDATER_SCREENSHOT=/path/to/shot.png`. When cutting a tagged release (`vX.Y.Z`), follow the `release` skill (`.agents/skills/release/SKILL.md`).
