# Changelog

All notable changes to ShadowFileSync will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.2] - 2027-01-01

### Changed
- Added a parallel, TOCTOU-safe local permanent deletion and empty-directory removal path (`src/engine/apply/delete.rs`) grouped by depth and parent directory, using pinned Unix directory descriptors (`openat2(RESOLVE_NO_SYMLINKS / RESOLVE_BENEATH)`, `statat`, `unlinkat`, with component-wise `openat` fallback on macOS/older kernels) and live parent + single-handle identity verification on Windows—cutting 15,000-file bulk permanent deletion time by ~3x while verifying live root paths, parent chains, source absence, and target file identity on every item.
- Eliminated per-file active-task mutex locking and `PathBuf` allocations in headless CLI batch runs via `Progress::track_with` (`ActiveTracking`), and replaced global Rayon thread-pool publication in `peer_batch::transfer_window` with a lazily created scoped pool so worker threads and TLS buffers are reclaimed cleanly.
- Extended bounded, cancellable `CheckedParents` reuse to local moves, preview parent checks, Desktop GUI (`can_prompt()`) runs, and version archiving (`ArchiveParents` with monotonic generation invalidation), and added `Commit::note_if_untrusted_dev` to avoid redundant `symlink_metadata(parent)` syscalls on Linux.
- Improved platform-specific I/O: Windows single-handle `entry_meta_and_id` queries, `FILE_SUPPORTS_BLOCK_REFCOUNTING` probing before ReFS block-cloning `set_len`, lazy `clear_readonly` only on `PermissionDenied`, and Linux `copy_file_range` 8 MiB chunking + `fadvise(Sequential)` on local fast media.
- Updated `README.md` with comprehensive FreeFileSync 14.14 benchmark tables (including total/net timings, CLI and desktop GUI RSS/PSS memory footprints, technical breakdown, and durability/reliability trade-offs).

### Fixed
- Unified macOS `F_FULLFSYNC -> F_BARRIERFSYNC -> fsync` fallback across `safety::sync_file_durable` and `safety::flush_directory` (covering `dir_lock`, remote download staging, version bridges/shared archives, and FFS history writers) so SMB, macFUSE, VirtioFS, and exFAT mounts returning `ENOTTY`/`ENOTSUP`/`EINVAL` do not fail or trigger false lock loss.
- Handled overwriting `FILE_ATTRIBUTE_READONLY` destination files on Windows in `Staged::publish` and `links::publish_entry` via handle-safe `clear_readonly` retry on `PermissionDenied` without mutating symlinks or junctions.
- Hardened pause/prompt and concurrent-modification safety across local moves (`moves_only()` revalidation after `verify_bytes`/pause), staging (`recheck_stage_parents_if_waited` verifying local root anchors and pre-`ensure_parents` `wait_epoch`), version archiving (`Store::archive` post-hash/post-validation parent rechecks), and windowed remote preflight (`ListedFreshness` scoped per window without sub-second WAN expiry).

## [0.3.1] - 2027-01-01

### Changed
- Added FastCopy-class local and peer file I/O optimizations: bounded decoupled producer-consumer read/hash/write pipelining with reusable thread-local buffers for solo large files (`>= 4 MiB`), single-pass source `XXH3-128` hashing with single-side destination read-back verification (cutting `--verify` disk reads in half while keeping Btrfs/XFS CoW reflinks), and `<= 64 MiB` sequential read/write burst batching for shared HDDs.
- Enabled Linux small-file batching (`batch` and `verified_batch`) under `--continue-on-error`, cutting resilient small-file sync latency by ~3x, and reduced open file descriptors during verified batches by releasing source handles once hashed.
- Reduced per-file Windows syscalls using handle-based `GetFileInformationByHandleEx(FileStreamInfo)` ADS enumeration, merged `created` + `modified` `SetFileTime` updates, `FILE_FLAG_SEQUENTIAL_SCAN` read hints, and zero-EOF-preserving extent preallocation (`FileAllocationInfo` on Windows NTFS, `F_PREALLOCATE` on macOS) across both local and Device Link transfers.
- Accelerated macOS brand-new small-file writes (`<= 4 MiB`) on local APFS and journaled HFS+ volumes by using `F_BARRIERFSYNC` (with `fsync` fallback) sealed by directory `F_FULLFSYNC` barriers at commit time.
- Added adaptive multi-worker local copying, lazy 256 KiB → 1 MiB buffer scaling, Linux `ioctl_ficlone` + chunked `copy_file_range`, and bounded large-file pipelining to `sfs-peer` and Android local folder sync.

### Fixed
- Hardened crash durability across untrusted and nested mounts (Linux/Android FUSE, legacy and modern `sdcardfs`, CIFS/SMB2/SMB/9P, macOS non-journaled FAT32/exFAT/FUSE, and nested submounts) with per-volume `syncfs` error latching, per-file `fsync` fallback, checked parent-directory flushing, and versioned archive subdirectory durability.
- Hardened `FlushFailure` error-chain propagation so writeback errors abort immediately in both `--continue-on-error` and interactive GUI modes without losing root causes or updating sync history.
- Bounded `CheckedParents` lifetimes with a 500 ms TTL, monotonic failure counters, and retry/pause invalidation across preflight, directory creation, batching, and peer downloads.
- Kept Linux-only `ioctl_ficlone` and `copy_file_range` off Android builds to prevent Android 8–13 Zygote seccomp `SIGSYS` crashes.

## [0.3.0] - 2026-12-31

### Added
- Native Android app built with Jetpack Compose and a shared Rust sync and peer engine (`sfs-protocol`, `sfs-peer`, `sfs-android-jni`) supporting Android ↔ Desktop, Android ↔ Android, and offline local folder sync.
- Redesigned Device Link v2 protocol with full-duplex pipelined transfers, concurrent disk writes, inline checksum verification, adaptive LZ4 compression, resumable large-file and delta uploads, original-byte transfer rates, files-per-second metrics, and seamless automatic re-pairing after one-sided trust removal.
- Desktop dual-side live scan progress cards in the main comparison view and Device Link sheet, including live item counts and current directories from connected peers.
- Android GitHub Actions universal APK builds (`arm64-v8a` + `x86_64`) signed with a stable debug keystore and included in tagged GitHub Releases.

### Changed
- Android sync wizard matches desktop filtering capabilities including all seven built-in ignore files (`.gitignore`, `.ignore`, `.rgignore`, `.dockerignore`, `.npmignore`, `.prettierignore`, `.eslintignore`), `CACHEDIR.TAG`, preset groups, Pending/All review tabs, concrete source/target directory direction cards, inline peer pairing, and keep-screen-on during transfers.
- Refreshed `README.md` with updated desktop and Android screenshots and documentation.

### Fixed
- Hardened peer filter parity, internal sync file exclusion (`*.ffs_db`, `*.ffs_tmp`, `*.sfs_tmp`, `*.ffs_lock`), version archiving layouts and atomic rollback, mid-batch revocation outcome preservation, controller registration lifecycle, and Linux `syncfs` coalescing.
- Hardened desktop parent-directory cache invalidation across pause/prompt/retry waits (`wait_epoch`), Google Drive HTTP 401 refresh and stampede prevention across connect/stream/lock/bridge paths, async keyring deletion ordering, Windows WPD session pooling and MTP folder-cache recovery, Linux `usbfs` owned DMA buffers, Windows `StageDir` identity checks, and `PeerRemote::mkdir_exclusive` symlink/lock guards.
- Hardened Android preview override/execution serialization, read-only peer mode normalization, IPv4-only NSD discovery with API 34+ `ServiceInfoCallback`, infinite-scroll pagination error handling, and 120Hz overlay recomposition isolation.

## [0.2.9] - 2026-12-25

### Changed
- Reduce repeated directory checks and allocation during folder scans and local small-file copies.
- Device Link reads small files directly into transfer records, reuses hashing buffers and groups consecutive matching blocks in large-file updates. The wire format is unchanged.

### Fixed
- Device Link checks that a staged file still matches the open writer before publishing it. Cleanup leaves a replacement at the temporary path alone.
- Stop comparison if Device Link omits the requested directory or sends an invalid path component. Detect file length changes during hashing and delta uploads.
- Recheck local file identity when validating content before a destructive operation.

## [0.2.8] - 2026-12-24

### Changed
- Give the folder path, Browse button and folder options menu a dedicated row in the sync workspace.
- Batch verified local small-file staging on Linux while keeping source handles open, checking every staged file before publication and adapting batch size to available file descriptors.
- Reduce Device Link round trips for directory creation and deletion. Reuse opened-file metadata during transfer and hashing, and hash peer files without downloading their contents.

### Fixed
- Preserve directory creation order and reject peer directories that appeared after comparison.
- Recheck source and target identities during retry and deletion flows to protect edits made after preview.

## [0.2.7] - 2026-12-24

### Changed
- Choose local folders, linked devices, FTP/SFTP servers, Google Drive or MTP storage from the menu beside Browse. Change comparison, sync direction and file protection from the folder bar.
- Review the sync direction and protection before comparing. Results show which side is highlighted and how many checked operations a filter hides. The confirmation dialog groups warnings and keeps post-sync commands and mail recipients visible.
- Open real-time monitoring and version history from the task toolbar. Device Link separates connection controls from permissions and trusted devices.
- Choose a folder pair directly in the performance and pair settings. Set FreeFileSync batch options in the export dialog. The option to compare again after syncing is under **Preferences → Data & History**.

### Fixed
- Cancelling a batch export leaves the original task and comparison preview intact. Manual Google Drive token entry keeps focus while typing.
- Single-folder browsing no longer flags intentionally empty sides as missing. MTP folder labels distinguish storage locations on the same device.
- Large selections no longer require checking every highlighted row on each redraw.

## [0.2.6] - 2026-12-22

### Fixed
- Content comparison now records digests for files present on only one side and for pairs with different sizes. This prevents a stale mirror preview from deleting or overwriting edits that preserved both size and modification time. These comparisons can read more data, especially on remote storage.
- Sync and manual edits check local directory and hard link identities when the filesystem provides them. Replacing an affected parent directory after comparison invalidates the preview even when the directory itself had no planned action.

## [0.2.5] - 2026-12-22

### Fixed
- Real-time mirror and Command Watch jobs check the identity of root directories and followed external links before applying changes. If a root or link target is replaced between passes, the job waits instead of syncing against an empty directory. On Unix, directory birth time guards against inode reuse.
- Watch jobs on filesystems or remote protocols without stable directory IDs now run with a warning in stderr, run reports, emails and the desktop status bar.
- A volume renamed in `[VolumeName]` within one watch interval can remount quickly again. In-place replacements and symlink swaps remain rejected.
- Device Link keeps the trusted badge beside nearby device names when long names shorten.

## [0.2.4] - 2026-12-22

### Changed
- Device Link still uses protocol v1. **Update both computers to v0.2.4 together.** The new file stream requires support on both devices.
- Device Link sends small files individually. The sender can read and send more files while the receiver writes, verifies and publishes earlier files. Each file receives its own confirmation.
- Each device controls its own data buffer in **Preferences → Peer transfers**. The size defaults to 256 MiB and can range from 4 to 1024 MiB. The previous in-flight limit does not carry over.
- The desktop uses recent byte and item counts to smooth transfer rates and remaining time estimates. It hides stale estimates when progress stops.
- Manual sync still refreshes comparison results by default. Turn off **Compare again after sync** in the confirmation dialog or under **Preferences → Data & History** to clear the list and compare manually before the next sync. New conflicts will only appear at the next comparison.

### Fixed
- A reconnect can recover missing small-file confirmations without overwriting or archiving the same file twice. A replacement connection takes over from a stalled upload.
- On Unix, Device Link checks directory identities before deletion and rejects a directory that replaced the one in the preview.

## [0.2.3] - 2026-12-22

### Changed
- Two-sided comparisons open on Pending. Select All to see unchanged and skipped entries. Switching tabs does not change the sync plan.
- New jobs send replaced and deleted files to the recycle bin by default. Turn on Keep versions to archive them instead. Existing versioning settings are preserved.
- When a destination has no recycle bin, the sync preview warns about permanent deletion and shows the affected side and file count. The CLI prints the warning before writing and includes it in JSON and logs. A failure while using a supported trash service does not trigger permanent deletion.
- macOS uses the native file manager to recycle files during sync. Linux uses same-volume moves for the home trash and avoids repeated searches for a free name.
- Device Link scans apply ignore rules on the computer that holds the files. Matching rule files and cache markers need only a digest. The controller fetches missing rules in batches and checks both sides before syncing.
- Device Link batches checks, versioned overwrites, moves and retention cleanup. Small files and large assets can transfer concurrently and reuse the same in-flight budget. Peers check portable history locally when only a revision check is needed.
- Device Link still uses protocol v1. Update both computers together. Earlier builds lack the required scan and transfer capabilities.
- Automatic scheduling uses ten FTP file workers and adapts to server connection limits. A single-slot FTP service can still copy between two remote folders by staging the data locally.
- SFTP uses up to eight traversal sessions by default and larger buffers for long transfers. FTP, SFTP and Google Drive check groups of files from fresh directory listings. Drive reuses the verified object ID for read-back and can send larger resumable upload ranges.
- Network mounts and remote services start large assets alongside small files. Linux and macOS can check SMB directory entries in parallel.

## [0.2.2] - 2026-12-22

### Fixed
- Real-time mirror jobs wait for the original directory when a followed external link points to a directory that goes offline or is replaced. This prevents an empty replacement from triggering deletions on the other side.
- Command Watch preserves a change to another file when the running command also updates the file that triggered it.
- Post-sync commands no longer leave a reader thread and pipe open when a child process inherits standard error. On Unix, the desktop also reaps exited file viewers.
- Content comparison detects files that grow or shrink between directory enumeration and reading. Manual edits and copies retain cleanup warnings after the automatic recheck.
- Device Link discards stale directory listings after a refresh, prefers current device addresses and releases expired connections. Linux releases cached GVFS mount paths when the last connection to an MTP device closes.

### Changed
- Large exclusion reports use less memory. Scans reuse more of their existing storage, and manual operations release the previous preview before rechecking.
- The remote folder picker shares cached directory listings and keeps up to 512 back and forward history entries per session.

## [0.2.1] - 2026-12-21

### Added
- The main window title, Help and About show the Git tag for the current commit or its short hash for untagged builds. You can select and copy the version in Help and About.

### Changed
- The sidebar now starts with Sync Tasks, leaving more room for the task list.
- Desktop labels, tooltips and window titles use spacing and punctuation in place of middle dot separators across all four interface languages.

### Fixed
- Device Link keeps the rename button next to the local device name. Long names shorten with an ellipsis so the device badge and button stay on one line.

## [0.2.0] - 2026-12-21

### Added
- Device Link (protocol v1) lets you pair two computers and run comparisons and syncs from one device. Find peers on the LAN or connect by IP across subnets, Tailscale or ZeroTier. Discovery and listening start when you open Device Link.
- Connections use mutual TLS 1.3 and pinned device identities. Confirm six digits and three colors on first pairing. The remote computer can restrict access to selected folders, enable read-only mode or disconnect at any time.
- The remote folder picker shows which side you are choosing and the full destination path. Browse drives, favorites and recent folders, filter large directories, create folders and navigate by keyboard. Device Link is available in Simplified Chinese, English, Traditional Chinese and Japanese.
- Remote scans and content checks run on the peer. Batched preflight checks, pipelined small-file transfers, adaptive LZ4 compression and resumable large-file transfers reduce network traffic and round trips.
- Set the shared upload and download in-flight limit in Preferences → Peer transfers or in Device Link. The default is 32 MiB, adjustable from 4 to 256 MiB before LZ4 compression.

### Fixed
- Device Link checks file contents when a loss of subsecond timestamp precision could cause a false update. File details now show fractional seconds.
- Transfers can recover from short interruptions and recognize a lost commit receipt. The receiver rechecks destinations before replacement and verifies staged data when verification is enabled. Incomplete copies stop subsequent mirror deletions.
- Device Link preserves existing or replaced writer locks, checks file identity on packed downloads where available and stops a deletion batch on its first error.
- An unsuccessful SFTP link probe now preserves files created at the probe path by another writer.
- The macOS icon now has transparent margins at all Finder and Dock sizes.

## [0.1.14] - 2026-12-21

### Changed
- Direct USB MTP transfers now use 2-URB pipelining, `GetObjectPropList` batching, and improved PTP cancel recovery for faster, more reliable device sync.
- Desktop comparison views reclaim memory aggressively after scans while preserving table sort and search caches.

### Fixed
- A failed rename after a copy now leaves the operation incomplete and preserves the previous sync history. This prevents a later two-way sync from undoing the source rename.
- Mirror jobs that copy permissions or extended attributes now copy files instead of reusing a destination file with potentially different metadata.
- Filtered syncs apply the requested metadata to newly created local parent folders. Two-way sync remembers those folders after a successful transfer so removing a filter no longer brings back deleted folders.
- Archiving a local file with multiple hard links now saves an independent copy. Editing a remaining link no longer changes the archived version.
- Replace archives keep earlier versions accessible when a file becomes a directory or a directory becomes a file.
- If a timestamp would make a file name longer than 255 bytes, versioning uses a timestamped folder and keeps the original name.
- `.dockerignore` and `.npmignore` descended directories now retire files deleted on both sides cleanly from sync history and preserve dual-rename detection; single-segment `.npmignore` negations (`!*.md`) properly descend into excluded directories.
- Two-way history baseline checks now honor configured time tolerance and time-shift offsets, and `min_kb`/`max_kb` size limits no longer exclude direct symbolic links.
- Fixed Copy-To directory selection for case-variant right-side children and prevented out-of-selection endpoints of moved files from being copied when switching source modes.
- Fixed partial ("Sync Selected") runs with `Style::Replace` leaking displaced backup files, macOS moved-archive rollback on fsync failure, local `.sync.ffs_db` parent directory fsync, Windows directory case-rename identity checks, sealing >32 read-only new directories under case-renamed ancestors, and `lock_directories = false` on custom/bridged vaults.
- Hardened Google Drive, OAuth, SFTP, FTPS (rustls), MTP (Linux GVFS / macOS / Windows WPD), staging recovery, and remote directory locking so long Windows WPD transfers no longer starve lock heartbeats.
- Fixed CLI `--realtime` phantom rechecks when watching synced roots, skipped empty 0-item desktop log reports on no-op automatic monitor wakeups, and fixed Unix/Windows `%CHANGE_PATH%` / `%CHANGE_ACTION%` variable expansion.
- Fixed desktop focus/shortcut guards, modal overview multi-select and docking scope preservation, window-close and unsaved-settings confirmations, non-blocking remote credential hints, remote monitor credential resume, background filtered log export, progress percentage capping, and four-language translations.

## [0.1.13] - 2026-12-20

### Fixed
- The sync progress window now shows an active file and the number of parallel operations. Completed files no longer displace transfers still in progress.
- Progress messages identify the operation and show absolute paths, including both source and destination for copies, moves and renames. Long paths keep the file name visible and show the full path on hover. All four interface languages are supported.

## [0.1.12] - 2026-12-19

### Changed
- Updated the desktop UI framework and renderer to CPUI 0.4.0, retaining the existing Lucide icons.

## [0.1.11] - 2026-12-19

### Changed
- Large comparisons use less memory for directory listings, file metadata, sync history and result filters. Existing sync histories remain compatible.
- Real-time monitoring limits queued previews and releases the previous sync plan before checking the results of a write.

### Fixed
- Repeated comparisons on Linux with glibc now return unused memory to the system after large scans and before the command-line monitor waits for changes.

## [0.1.10] - 2026-12-19

### Changed
- Windows now reads file IDs, sizes and modification times together when scanning ordinary local folders, avoiding a second directory listing.
- Linux uses the existing worker pool to read metadata in batches for large directories on SSDs, NVMe drives and RAM disks.
- macOS now uses `getattrlistbulk` for local APFS directories. Special entries and incomplete results trigger a fresh standard directory scan.
- All platforms still scan the selected folders on every comparison. These changes require no persistent file index or administrator privileges.

## [0.1.9] - 2026-12-19

### Fixed
- Windows now shows familiar drive and network share paths such as `C:\Photos` and `\\nas\Photos` in folder fields, comparison results, progress, dialogs and logs. Copied full paths use the same format.
- Viewing a task preserves its original paths for file operations and sync history, including extended-length Windows paths.

## [0.1.8] - 2026-12-19

### Fixed
- Linux now checks for writeback errors before mirror deletions and history updates. A failed flush stops the run and preserves the previous sync history.
- Failed or cancelled transfers no longer remove files that replaced a temporary file. Staging directory cleanup preserves unrelated entries.
- Fixed a deadlock when rolling back a replacement in a version store involving a remote endpoint.
- Keep previous backups until the replacement and its index have been saved. Rollback checks the original and archived copies before removing a backup.

### Added
- Linux regression checks for disk errors, interrupted copies, restart recovery and randomized two-way changes with local and portable history.

## [0.1.7] - 2026-12-19

### Changed
- Reduced repeated directory checks for jobs with many folder pairs and sped up portable history writes for large directory trees.
- Two-way sync skips rewriting unchanged local history. Detailed reports use less memory, and restoring large selections of versions takes less preparation.
- Linux desktop sync now batches eligible small file writes. MTP transfers can stream directly to the destination, and SFTP version cleanup batches directory checks while retaining individual checks before deletion.
- Moved task imports, report listing, CSV writing and manual saves to background workers. Reused search and sort results when filtering large comparisons.

## [0.1.6] - 2026-12-19

### Changed
- Choose from seven built-in ignore files in the desktop app and CLI, including `.eslintignore`. Each file uses its own predefined syntax. Custom filenames and syntax prefixes are no longer accepted.
- Existing tasks migrate compatible ignore settings automatically. If a task contains unsupported entries, comparison stops until you review and remove them in Filters (F7). Add equivalent exclusion rules before removing the old settings to keep files protected.

### Fixed
- Task settings and preferences now use the main application icon. Windows also uses the application icon in the task switcher.

## [0.1.5] - 2026-12-19

### Fixed
- Preserved unresolved updates and rename conflicts across partial two-way syncs. Real-time checks now record identical additions on both sides so later deletions propagate correctly.
- Rejected stale selections and files replaced after comparison, including replacements through hard links. Improved handling of incomplete directory copies and scan errors.
- Protected other writers' files during failed SFTP uploads and link probes. Improved FTP retry handling, mobile device enumeration, transfer validation and cancellation.
- Fixed desktop selection changes, pause and resume, stale remote edit previews and slow live logs. Prevented automatic exit or power actions when edits, errors or conflicts need attention.
- Avoided extra console windows in Windows release builds and preserved redirected command-line output.

## [0.1.4] - 2026-12-19

### Fixed
- **Sync engine & versioning**: Hardened staging publication, Windows directory-symlink replacement, history parent normalization, two-way deleted-directory/omitted-rename baselines, file-handle/FD tracking across followed symlinks, directory lock lease waits, and cross-device/remote `Style::Replace` backup rollback so previous backups are preserved until live commit succeeds.
- **Ignore-file filtering**: Isolated custom ignore files from ripgrep/git precedence, fixed positive/negative character-class slash exclusion and hyphen/POSIX-class range handling in `.dockerignore`/`.npmignore`/`.prettierignore`, replaced `fancy-regex` with a memoized ReDoS-free `Extglob` matcher for nested negative extglobs, and fixed `.dockerignore` negation descent boundary matching.
- **Remote backends (Drive, MTP/PTP, WPD, OAuth)**: Fixed MTP/PTP `SendObjectPropList` size ordering, USB bulk-framing cleanup when a source file grows mid-upload, WPD missing imports and streaming bounds, MTP mtime verification exemptions in cross-endpoint archives, Drive resumable/shortcut/pagination edge cases, OAuth redirect handling, and serialized keyring writes with error reporting.
- **Watch, migration & CLI**: Hardened Unix command-watch variable quoting across nested command substitutions, backticks, and compound keywords (`if`/`then`/`case`), fixed watch polling/rollover, migration/export edge cases, `Overrides::has_rules()` (`additional_shifts`), and CLI batch/post-sync error propagation.
- **Desktop UI & Windows shell**: Prevented multi-select right-click actions from mutating selection sides or silently bypassing recycle confirmation on side mismatch, prevented tray auto-close from hiding the app with no tray icon when close is vetoed, deferred remote-editor plan resets while busy or modal dialogs are open, fixed legacy archive restore auto-recompare behavior, and released Windows `ITaskbarList3` COM pointers explicitly on main-window close instead of inside a TLS destructor.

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
