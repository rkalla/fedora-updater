# Offline Test Fixture Corpus

Checked-in, deterministic, offline test inputs for unit, functional, and end-to-end suites.

`tests/common/fixtures.rs::ALL_FIXTURES` is the single canonical manifest of all fixtures in this directory, enforced against files on disk by `tests/fixture_corpus.rs`.

## Usage in Tests

Integration tests import `mod common;` and read fixtures via `common::fixtures`:

- `read_fixture("dnf/check_update_classic.txt") -> String`
- `read_fixture_bytes("dnf/apply_happy_kernel.txt") -> Vec<u8>`
- `read_fixture_json::<T>("...") -> T`
- `read_fixture_value("fwupd/get_updates_multi_device.json") -> serde_json::Value`
- `read_flatpak_fixture("flatpak/check_system_nvidia_extension.json") -> FlatpakFixture`

## Adding a Fixture

1. Place the file under the appropriate domain subdirectory (e.g., `dnf/`, `flatpak/`, `fwupd/`, `toolchains/`, etc.).
2. Add its relative path to `ALL_FIXTURES` in `tests/common/fixtures.rs`.
3. Verify the corpus with `cargo test --test fixture_corpus`.
