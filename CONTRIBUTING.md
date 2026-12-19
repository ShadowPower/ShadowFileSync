# Contributing to ShadowFileSync

Contributions, bug reports, and pull requests are welcome.

## Development Prerequisites

- Rust 1.89 or newer (`rust-version = "1.89"`).
- **Linux**: `build-essential cmake libssl-dev libdbus-1-dev pkg-config libfontconfig1-dev libxkbcommon-dev libwayland-dev`.
- **macOS**: Xcode Command Line Tools.
- **Windows**: MSVC Build Tools (or MinGW-w64) and Windows SDK for signing/packaging.

## Verification Checklist

Before submitting a pull request, run:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
```

On Linux, run `python3 scripts/check_reliability.py` after the release build. It requires `strace` and Python 3.11 or newer. The script injects write failures, kills a copy during staging and checks recovery in temporary folders. Use `--seed 47 --rounds 100` to exercise a longer sequence of two-way edits with both local and portable history.

Additional remote and desktop regression scripts are available in `scripts/`.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in ShadowFileSync shall be dual-licensed under `MIT OR Apache-2.0`, without any additional terms or conditions.
