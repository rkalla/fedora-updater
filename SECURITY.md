# Security Policy

## Supported Versions

Security fixes are applied to the `main` branch and included in subsequent releases.

| Version / Branch | Supported |
|---|---|
| `main` / latest release | Yes |
| Older commits / builds | Best effort — please update to `main` first |

## Privilege & Security Boundaries

Fedora Updater is designed around a strict separation between the unprivileged GUI and privileged package/firmware operations:

- The desktop GUI runs entirely as the unprivileged user.
- Update discovery and history queries via `dnf5daemon-server` D-Bus open sessions with empty config overrides (`{}`) and never request admin elevation.
- Native privileged transactions run through Polkit-authorized Fedora system services (`dnf5daemon-server`, `fwupd`, `systemd-logind`).
- When the CLI fallback (`fedora-updater --helper`) is launched via `pkexec`, it executes only fixed, hardcoded allowlisted command arrays for `/usr/bin/dnf` and `/usr/bin/fwupdmgr` defined in [`src/helper_protocol.rs`](src/helper_protocol.rs), clears inherited environment variables before spawning children, and relies on no environment overrides inside helper mode.
- CLI fallback applies fail closed rather than silently escalating scope or mode: when `dnf5daemon-server` or `fwupd` D-Bus is unavailable, partial per-item selections are refused instead of falling back to `dnf update -y` or `fwupdmgr update -y`, and DNF CLI fallback also refuses `DownloadOnly` and `OfflineOnReboot` rather than escalating to a live install (enforced in [`src/orchestrator/apply.rs`](src/orchestrator/apply.rs) and reflected in UI selection/menu gating in [`src/ui/window/render.rs`](src/ui/window/render.rs) and [`src/ui/window/widgets.rs`](src/ui/window/widgets.rs)).
- Rejected UI state transitions fail closed in `dispatch()` ([`src/ui/window/dispatch.rs`](src/ui/window/dispatch.rs)) before mutating UI state or spawning worker threads, and `state::reduce` ([`src/state.rs`](src/state.rs)) rejects duplicate `Event::StartCheck` events while `Authenticating`, `Checking`, or `Running`.

### Deployment Trust Models (System Install vs. Portable Binary)

- **System Install — RPM or `./scripts/install-helper.sh` (Hardened Default):** `/usr/bin/fedora-updater` is owned by `root:root` (`0755`, neither group- nor world-writable) and paired with `/usr/share/polkit-1/actions/dev.fedora.Updater.policy` (`dev.fedora.Updater.helper`, `org.freedesktop.policykit.exec.path = /usr/bin/fedora-updater`, `auth_admin_keep`). Whenever a verified regular, root-owned, executable, non-group/world-writable `/usr/bin/fedora-updater` exists, `pkexec` elevation unconditionally prefers `/usr/bin/fedora-updater --helper` ahead of `current_exe()` (ignoring `FEDORA_UPDATER_HELPER`), ensuring elevation binds to the installed Polkit policy and never elevates a user-writable binary or environment-overridden path over the system package.
- **Portable Tarball — `./bin/fedora-updater` (Convenience Mode):** When `/usr/bin/fedora-updater` is not installed, `helper_path()` falls back to `current_exe()`, elevating `current_exe() --helper` via Polkit's generic `org.freedesktop.policykit.exec` action. Users running portable builds should keep the binary in a trusted, non-shared directory writable only by their own user account.
- **`--helper` Isolation Guarantees:**
  - Accepts no extra CLI arguments after `--helper` and executes only static, hardcoded `argv` allowlists for `/usr/bin/dnf` and `/usr/bin/fwupdmgr` ([`src/helper_protocol.rs`](src/helper_protocol.rs)).
  - Clears inherited environment variables via `env_clear()` and sets a minimal fixed environment (`PATH=/usr/sbin:/usr/bin`, `LANG=C.UTF-8`, `LC_ALL=C.UTF-8`, `TERM=dumb`, `PYTHONUNBUFFERED=1`).
  - Frames every child stdout/stderr line on the wire with `__LINE__ ` (committed) or `__DRAW__ ` (carriage-return live updates) so child or RPM scriptlet output cannot spoof `__END__ <code>`, `__DRAW__ `, or `__BYE__`.
  - Installs `PR_SET_PDEATHSIG(SIGKILL)` on itself and spawned children, places each child in its own process group (`process_group(0)`), and monitors `stdin` EOF so in-app cancellation or GUI exit terminates active UID 0 child groups cleanly without relying on cross-UID `kill(2)`.
  - `FEDORA_UPDATER_HELPER_DIRECT`, `FEDORA_UPDATER_TEST_MODE`, and `FEDORA_UPDATER_HELPER` are unprivileged GUI-side dev/test knobs read only in [`src/privilege/session.rs`](src/privilege/session.rs) and never inside `--helper`; `FEDORA_UPDATER_HELPER` is honored **only** when direct non-`pkexec` mode (`FEDORA_UPDATER_HELPER_DIRECT` or `FEDORA_UPDATER_TEST_MODE`) is active and is never passed to `pkexec`.

## Reporting a Vulnerability

Please **do not** report security vulnerabilities (especially privilege-escalation, Polkit bypass, helper command injection, or D-Bus policy issues) in public GitHub issues.

Instead, please report them privately:

1. Check whether [Private Vulnerability Reporting](https://github.com/rkalla/fedora-updater/security/advisories/new) is enabled on the repository and submit a confidential GitHub Security Advisory.
2. Include a clear description of the vulnerability, affected file(s) or command paths, reproduction steps, and potential impact.

We will acknowledge reports promptly, investigate, and coordinate a fix before public disclosure.
