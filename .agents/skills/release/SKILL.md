---
name: release
description: >-
  Cut and verify a tagged Fedora Updater release (Cargo.toml version sync,
  5-gate verification including rustfmt, RPM and portable tarball packaging via
  scripts/package-release.sh, and v* tag GitHub Actions release verification).
---

# Cutting a Fedora Updater Release (`vX.Y.Z`)

Activate this skill when bumping `Cargo.toml` for a new release, packaging RPM /
tarball artifacts, or pushing a `v*` release tag.

## 1. Pre-Release Verification

1. Update `version = "X.Y.Z"` in `Cargo.toml` (and `Version:` in `packaging/fedora-updater.spec` if kept in sync, plus `Cargo.lock` via `cargo check` / `./build`).
2. Run all five verification gates (requires `gtk4-devel`, `libadwaita-devel`, and `blueprint-compiler` on Fedora, or verify in CI container `fedora:latest` / `fedora:44`):
   ```bash
   cargo fmt --all -- --check
   cargo test
   ./scripts/test-ui-headless.sh
   cargo clippy --all-targets -- -D warnings
   ./build
   ```

## 2. Optional Local Package Dry-Run (Fedora Hosts with `rpm-build`)

`.github/workflows/release.yml` packages inside `fedora:44` automatically on `v*` tag push. To dry-run packaging locally on Fedora:

```bash
./scripts/package-release.sh --version X.Y.Z
(cd dist && sha256sum -c SHA256SUMS.txt)
```

## 3. Tag Parity & GitHub Release

`.github/workflows/release.yml` fails closed if the git tag `vX.Y.Z` does not exactly match `Cargo.toml`'s `version`:

1. Land the version bump on `main` and confirm `CI` passes.
2. Create and push the matching tag:
   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```
3. Verify the `Release` GitHub Actions workflow completes green (`gh run watch --exit-status`) and attaches `.rpm`, `.tar.gz`, and `SHA256SUMS.txt` to the GitHub Release.
