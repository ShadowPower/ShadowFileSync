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

Additional remote and desktop regression scripts are available in `scripts/`.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in ShadowFileSync shall be dual-licensed under `MIT OR Apache-2.0`, without any additional terms or conditions.
