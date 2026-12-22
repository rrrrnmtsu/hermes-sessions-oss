# Hermes Sessions

[日本語](README.ja.md) · Unofficial developer preview for macOS

Find a saved Hermes Agent conversation by title, directory or profile and review its Markdown in a terminal. The Rust UI keeps the connection, profile and session ID together, so identical IDs on different hosts stay separate. A Python bridge connects to an existing installation. This is not a hosted service.

## Try without an account

From the checkout, with rustup, Xcode command line tools and Python 3 installed:

```sh
cargo build --locked --release
target/release/hermes-sessions --snapshot 100x24
cargo test --locked --release
```

The first build downloads crates. The snapshot renders an empty terminal view without opening a session. Tests use synthetic examples, including identical IDs across profiles and Markdown containing control characters.

## Connect your own installation

Keep this checkout in place: the binary locates `bridge/main.py` relative to its build tree. With a compatible Hermes CLI and herdr installed, start in a disposable profile first:

```sh
python3 scripts/launch.py --help
python3 scripts/launch.py
```

The launcher resolves Python using `hermes --print-runtime-command`; alternatively set `HERMES_SESSIONS_PYTHON` to a compatible interpreter. Optional JSON settings live at `~/.config/hermes-sessions/config.json`. Configure SSH only for trusted hosts. `--herdr` requests a dedicated workspace. No hosted credentials or databases are supplied.

**Not read-only.** Resuming or sending turns can invoke tools and incur model charges. Pinning, renaming and archiving can change session state. Some actions require a recognized Hermes runtime and may refuse newer versions. Back up your data first. Local caches and drafts may contain sensitive text. Live SSH, production sessions and compatibility across Hermes releases are not covered by the smoke tests.

## Contributing

Please reproduce problems with synthetic data. Do not attach real transcripts, host addresses, tokens or databases. Include OS and version information, the expected result and a regression test. Source only, MIT; third-party crates keep their own licenses (see `Cargo.lock` and `cargo metadata --format-version 1`). Not affiliated with Nous Research.
