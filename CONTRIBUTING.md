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

## Performance checks

Keep a copy of the previous release binary for comparison. The scan benchmark alternates both builds after a warmup, checks item counts and verifies copies with SHA-256 outside the timed interval. Use `--disk` to place the temporary trees on the filesystem being measured.

```sh
python3 scripts/compare_scan.py /path/to/baseline target/release/shadowfilesync --disk /tmp --rounds 9
SFS_BENCH_DIRS=40 SFS_BENCH_RANDOM=1 SFS_BENCH_CONTENT=1 cargo test --release --locked --bin shadowfilesync peer_desktop_small_files_bidirectional -- --nocapture
SFS_BENCH_FILES=1500 SFS_BENCH_BYTES=65536 cargo test --release --locked --bin shadowfilesync peer_desktop_versioned_overwrites -- --nocapture
```

The Device Link tests run on loopback. Set `SFS_BENCH_RTT_MS=15` on the last command to simulate a longer round trip.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in ShadowFileSync shall be dual-licensed under `MIT OR Apache-2.0`, without any additional terms or conditions.
