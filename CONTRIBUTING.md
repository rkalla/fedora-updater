# Contributing to Fedora Updater

Thank you for your interest in contributing! Whether you are fixing a bug, refining GNOME / Libadwaita UX details, or improving DNF/Flatpak/fwupd backend reliability, contributions are very welcome.

## Development Setup

### Prerequisites (Fedora 42+ / Fedora 44 recommended)

```bash
sudo dnf install gtk4-devel libadwaita-devel blueprint-compiler gcc pkgconf-pkg-config rust cargo
```

(`libflatpak.so.0` is loaded dynamically at runtime via `dlopen`, so `flatpak-devel` is not required to compile. CI verifies this boundary via `readelf -d` and runs the live `libflatpak.so.0` ABI probe against `flatpak-libs` on every push and PR.)

### Building

```bash
./build          # stripped LTO release binary → ./bin/fedora-updater
./build --debug  # faster unstripped debug binary → ./bin/fedora-updater
```

## Rapid UI Iteration with Preview Presets

You do not need real pending system/firmware updates to test or design UI states. Launch any built-in sample state with `FEDORA_UPDATER_PREVIEW`:

```bash
FEDORA_UPDATER_PREVIEW=ready-native ./bin/fedora-updater
FEDORA_UPDATER_PREVIEW=running-sparkline ./bin/fedora-updater
FEDORA_UPDATER_PREVIEW=history ./bin/fedora-updater
FEDORA_UPDATER_PREVIEW=done-reboot ./bin/fedora-updater
```

See [`src/ui/preview.rs`](src/ui/preview.rs) for the full list of presets (`idle`, `checking`, `ready`, `ready-warn`, `running`, `done-partial`, `failed`, `log`, etc.), or pass `FEDORA_UPDATER_SCREENSHOT=/path/to/shot.png` to capture a window snapshot automatically.

## Running the Test & Lint Suite

Every pull request should pass all five checks with zero warnings:

```bash
# 1. Consistent rustfmt formatting
cargo fmt --all -- --check

# 2. Fast offline unit, state-machine, functional, and pipe E2E suite (< 1s)
cargo test

# 3. Headless GTK4 / Libadwaita widget, row, window, and dialog E2E tests
./scripts/test-ui-headless.sh

# 4. Strict Clippy check
cargo clippy --all-targets -- -D warnings

# 5. Release binary build
./build
```

Opt-in live-host tests that hit real `/usr/bin/dnf` or host D-Bus services are annotated with `#[ignore]` and can be run manually with `cargo test -- --ignored`.

## Architectural & Security Invariants

Please preserve the core invariants documented in [`AGENTS.md`](AGENTS.md#non-negotiable-invariants) (zero-password D-Bus checks/history, strict `--helper` command allowlist, single portable binary without `tokio` or GSettings, 100% offline deterministic `cargo test`, and the 80/20 built-in toolchain vs. Custom Hook boundary).

## Opening a Pull Request

- Keep changes focused and well-scoped.
- Add or update unit/functional/UI tests covering new behavior or bug fixes.
- Run all checks listed above before pushing.
- If modifying Blueprint templates ([`src/ui/window.blp`](src/ui/window.blp)) or CSS ([`src/style.css`](src/style.css)), attach screenshots showing the updated UI.
