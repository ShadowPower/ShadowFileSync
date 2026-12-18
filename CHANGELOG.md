# Changelog

All notable changes to ShadowFileSync will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.3] - 2026-12-18

### Changed
- Expanded the built-in "System temp files" preset to exclude macOS AppleDouble (`._*`) and volume/AFP metadata (`.fseventsd/`, `.TemporaryItems/`, `.DocumentRevisions-V100/`, `.AppleDouble/`, `.AppleDB/`, `.AppleDesktop/`), Windows thumbnail/volume files (`ehthumbs.db`, `ehthumbs_vista.db`, `RECYCLER/`, `pagefile.sys`, `hiberfil.sys`, `swapfile.sys`), Linux volume metadata (`.Trash-*/`, `lost+found/`), Synology/QNAP NAS metadata (`@eaDir/`, `#recycle/`, `.@__thumb/`), and additional editor/Office lock files (`*.swo`, `*.swn`, `.~lock.*#`).

### Fixed
- Unescaped leading `\` on `.gitignore`-escaped preset rules (such as `\#recycle/`) when exporting tasks to FreeFileSync.

## [0.1.2] - 2026-12-18

### Fixed
- Fixed empty-pane "Select Left/Right Folder" buttons not filling the path bars after picking a folder by registering `pending_dir_pick` through a shared folder-picker helper.
- Fixed file/folder pickers in Copy To, Legacy Version Browser, External Apps, Post-Sync Actions, and Log Directory settings leaving inputs/switches stale until the next UI event.
- Fixed header/footer/tray/log fallback display when running Command Watch or viewing logs with an empty task list.

## [0.1.1] - 2026-12-18

### Fixed
- Hardened sync execution, decision propagation, directory lock handling, snapshot/file-ID tracking, and manual rename/recycle edge cases.
- Improved Google Drive remote reliability, lease management, and MTP/PTP USB device handling on Linux and macOS.
- Fixed version retention/bridge edge cases, real-time watch rollover, migration/export, job merging, and run log/report safety.
- Fixed desktop UI state handling across dialogs, history, monitor/command view, results table, settings, taskbar, tray, and workspace navigation.
- Consolidated release automation to 3 cross-building OS runners (Linux, Windows, macOS) producing all 6 architecture packages.

## [0.1.0] - 2026-12-18

### Added
- Dual-licensed under `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`).
- CLI flags: `--task <NAME>`, `--list-tasks`, `--tolerance`, `--shift-minutes`, `--export-csv`, `--quiet`, `--dry-run`, `--continue-jobs`.
- Configuration schema versioning (`schema_version`) and length-tolerant array serialization for `Settings` and `Job`.
- Keyboard row navigation (`Up`/`Down`/`Home`/`End`/`PageUp`/`PageDown` with `Shift` range selection) and ARIA labels in the main comparison table.
- Google Drive resumable uploads (`uploadType=resumable`) for files larger than 5 MiB and unified 403/429 rate-limit classification with `Retry-After` and jittered exponential backoff.
- Root Windows resource build script (`build.rs`) embedding the 256×256 `.ico` and `VERSIONINFO`, Linux AppStream metadata, and GitHub Actions release workflow.

### Fixed
- Prevented Windows panic when following symlinks pointing to another volume root.
- Hardened child process spawning to scrub all `SFS_*` environment variables (including `SFS_GOOGLE_CLIENT_FILE`) and removed bare Windows executable names from power actions in favor of Win32 `SetSuspendState` and `System32\shutdown.exe`.
- Enforced bounded reads on all JSON/XML/config files, rejected Windows UNC paths in imported sound/report settings, and blocked `..` traversal in `~` home-path expansion.
- Unified warning semantics across CLI exit codes, JSON/HTML reports, desktop run summaries, and email notifications.
- Pooled independent SFTP sessions up to `chan=N` instead of serializing channels over one `ssh2::Session` mutex, sorted multi-root remote lock acquisition, and narrowed local `sync.lock` around remote waits.
- Fixed OAuth loopback listener aborting on stray TCP connections, tray restoring window on normal Command Watch events, blocking UI-thread exports/saves/keyring calls, and MSIX missing `LICENSE-LUCIDE`.
