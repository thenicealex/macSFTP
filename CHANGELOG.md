# Changelog

All notable user-visible and security changes are recorded here. The format is
based on Keep a Changelog, and releases use Semantic Versioning
(`MAJOR.MINOR.PATCH`: major = breaking API change, minor = non-breaking API
change, patch = bug fixes; see `docs/release-process.md`).

## [Unreleased]

### Changed

- **russh 0.67.1**: upgraded the vendored SSH library from 0.62.2. RSA-SHA2 host-key verification still uses the local AWS-LC path, so the RustCrypto RSA private-key feature stays disabled. Rekeys now reject a changed server host key by default.
- **russh-sftp 3.0.1**: upgraded the SFTP client from 2.3. Transfer sessions keep 256 KiB write packets and 16 in-flight reads; browsing still uses the library defaults.
- **gpui-kit 1.1.0**: bumped the pinned UI kit while keeping official GPUI 0.3.0 via the `gpui-pre` backend.

## [0.10.1] - 2026-12-27

### Security

- **SSH Protocol Hardening**: a malicious server, or an attacker on the network path, could crash the app before authentication with a deeply nested host-key certificate, or break the connection task with malformed Curve25519 points or packet lengths. These are now rejected as protocol errors. Messages for channels that are not open are ignored (RUSTSEC-2026-0492), and `curve25519-dalek` is upgraded to 5.1.0 (RUSTSEC-2026-0620).
- **Known Hosts**: `@revoked` entries now honor `*`, `?`, and `!` patterns, so a key revoked with `@revoked *` is blocked everywhere. Host names compare case-insensitively, so retyping a pinned host in another case can no longer turn a host-key mismatch into a first-connection prompt.
- **Private Files in Transit**: `.macsftp-part-*` files are created with the source file's permissions instead of the default umask, so a `0600` file is no longer readable by other accounts while it is being transferred.
- **Download Quarantine**: downloads that launch, mount, install, or unpack without an execute bit (such as `.terminal`, `.fileloc`, `.pkg`, `.dmg`, and `.zip`) are now quarantined.

### Changed

- **Compact Window-Level Toolbar**:
  - Upgraded the transparent window titlebar chrome into a minimal window-level toolbar featuring a centered Command Palette trigger pill (showing the active window title and `⌘⇧P`) and right-aligned controls for **Compare Selected Files** (`⌘⇧D`), **Swap Active Tabs**, **Manage Servers**, and **Settings** (`⌘,`) while preserving native traffic-light clearance and window drag areas.
- **Keyboard & Packaging Polish**:
  - Added Return / `⌘Return` keyboard confirmation to the non-destructive large-file confirmation modals (`Edit Large File?`, `Preview Large File?`, and `Compare Large File(s)?`) so keyboard-driven workflows stay uninterrupted.
  - Updated `scripts/build_dmg.sh` to use `diskutil image create from` when available (avoiding macOS 26/27+ `hdiutil create` deprecation warnings) while falling back to `hdiutil create` on older macOS runners.
- **Unified "Servers" Terminology**:
  - Renamed user-facing "Saved Connections" / "Profiles" labels, placeholders, and status messages across Settings, the Connect picker, Command Palette, and empty-tab launchers to **Servers** while preserving existing search keywords.
- **Dependencies & Build Hygiene**:
  - Upgraded workspace dependencies (`notify` 9, `ssh2-config` 0.10, `sha2` 0.11, `flume` 0.12, `pkcs1` 0.8.0, `aws-lc-rs` 1.20.0, `tokio` 1.54.2, `tracing` 0.1.45), cleared all yanked transitive dependencies from `Cargo.lock`, and removed the unused `macsftp-core` dependency from `macsftp-test-support` for zero compiler warnings.

## [0.10.0] - 2026-12-18

### Added

- **Finder External Drag & Drop**:
  - Added support for dragging files and folders from Finder or other macOS apps directly onto a connected remote pane to start an upload plan, or onto a local pane to start an offline local copy, with non-shifting drag-over highlight, path sanitization, and clear status prompts when dropped onto an empty or disconnected pane.
- **Dual-Pane File Comparison (`Compare Selected Files`, `⌘⇧D`)**:
  - Added quick external diff comparison across the two active panes (`Local ↔ Local`, `Local ↔ Remote`, and `Remote ↔ Remote`) via the File menu, Command Palette, file context menu, and `⌘⇧D`, reusing the detected macOS diff tool (`/usr/bin/opendiff` or `code --diff`).
  - Isolated remote comparison snapshots under a dedicated `comparisons` temp directory (`<run-id>/<request-id>/{left,right}/<name>`) separate from `RemoteEditLifecycle`, skipped macOS quarantine tagging on comparison downloads, cleaned up failed/cancelled downloads immediately, and added a 100 MiB large-file confirmation modal (`LargeCompareConfirm`).
- **Quick Look Preview (`Space` / `⌘Y`)**:
  - Added read-only macOS Quick Look preview (`/usr/bin/qlmanage -p`) for single selected local or remote files via `Space` (coexisting with Finder-style type-select), `⌘Y`, the File menu, Command Palette, and file context menus.
  - Isolated remote preview downloads under a dedicated `previews` temp directory (`<run-id>/<request-id>/<name>`) separate from `RemoteEditLifecycle`, skipped macOS quarantine tagging, superseded stale in-flight previews cleanly, and added a 20 MiB confirmation modal (`LargePreviewConfirm`).
- **Remote & Local Permissions (`Permissions…`, `⌘⇧I`)**:
  - Added POSIX 9-bit `chmod` support (`000`–`777`, accepting `755` or `0755`) for both remote SFTP and local panes via the File menu, Command Palette, file context menus, and `⌘⇧I`.
  - Added a permissions modal (`ChmodModal`) with live two-way sync between the 3×3 Owner/Group/Others R/W/X matrix and octal input, plus an optional recursive toggle for directories that iterates safely without following symlinks and guards against modifying root `/`.
- **Background Transfer macOS System Notifications**:
  - Added zero-`unsafe` macOS system notifications via `/usr/bin/osascript` with strict `on run argv` parameter passing (no AppleScript string interpolation, sanitized control/Bidi characters, executed off the UI thread) for transfer plan completions, failures, and conflict prompts when no macSFTP window is active.
  - Added a **Notify on background transfers** toggle in `Settings → General → Transfers` (`transfer_notifications_enabled` in `config.json`, enabled by default), emitting one redacted summary per user-initiated plan while skipping internal edit/compare/preview downloads.
- **Transfer Exclusion Rules**:
  - Added configurable folder-transfer exclusion patterns in `Settings → General → Transfers` (persisted in `config.json` as `transfer_exclude_patterns`, empty by default with one-click presets such as `.DS_Store`, `node_modules/`, `.git/`, `target/`, `__pycache__/`, `*.log`, and `*.tmp`).
  - Matching uses linear-time case-insensitive `*`/`?` glob syntax (trailing `/` restricts to directories) and prunes excluded subtrees during recursive planning across uploads, downloads, local copies, and remote relays, while leaving explicitly selected top-level items and internal edit/compare/preview transfers unaffected.
- **Transfer Pause / Resume & Separate Upload / Download Bandwidth Limits (ADR-0009)**:
  - Added cooperative per-plan and global transfer pause/resume (`Pause All Transfers` / `Resume All Transfers` in the File menu, Command Palette, and Transfer Drawer with `pause.svg` / `play.svg` controls). Pausing immediately releases all SSH `TransferChannelLease` and `IdleChannelLease` slots and retains `.macsftp-part-*` files with verified `(size, mtime, committed_offset)` checkpoints; resuming continues from the exact committed byte offset (safely falling back to offset `0` if the source changed), while cancelling a paused transfer or quitting cleans up retained `.macsftp-part-*` files.
  - Added independent, live-adjustable upload and download bandwidth limits in `Settings → General → Transfers` (persisted in `config.json` as `transfer_bandwidth_limits`, with a clickable limit badge in the Transfer Drawer header), enforced via lock-free-when-unlimited async token buckets across SFTP uploads, downloads, and remote relays while leaving `LocalCopy` unthrottled.
- **Recursive Remote & Local Directory Search (`Search Folder…`, `⌘⇧F`)**:
  - Added unified recursive folder search for both remote SFTP and local panes via `View ▸ Search Folder…`, Command Palette, pane background context menus, and `⌘⇧F`, supporting substring and `*`/`?` glob wildcard matching plus case-sensitivity and hidden-file toggles.
  - Remote searches stream results in batches over an independent SFTP channel without blocking interactive browsing, skip symlink directories to prevent cycles, enforce bounded depth/result/directory limits, cancel immediately on dismiss/tab close/disconnect, and reveal/select clicked files after navigating to their parent folder.

### Fixed

- **Core, Storage & SFTP Stability**:
  - Unblocked transfer retries for failed plans and superseded failed planning roots, preserved active plans during terminal history clearing, and guarded cross-server remote-edit conflicts.
  - Fixed transfer plan cancellation races, leader-close trust-prompt handoff, credential drop handling, `@revoked` `known_hosts` checks, SFTP `LSTAT` / channel accounting / temp cleanup, and root-rename rewriting.
  - Held `FileLock` across `ProfileStore` Keychain and disk mutations, fixed `RecentsStore` deduplication, atomic memory state updates, and path Bidi sanitization.
- **App, UI & Platform Reliability**:
  - Gated pane shortcuts and actions while blocking overlays are open, aligned overlay z-order, handled remote-edit terminal transfer events, and fixed focus/recent-connection interactions and editor process reaping.

## [0.9.0] - 2026-12-15

### Added

- **Decoupled Dual-Pane Tabs & Position-Independent Sessions (ADR-0007)**:
  - Replaced the single window-wide tab bar with a compact top window chrome (housing **Swap Active Tabs**) and independent Left and Right pane tab bars with dedicated `+` buttons. Any tab in either pane can open a local folder, a remote SFTP connection, or an `Empty` launcher.
  - Added three ways to rearrange live sessions across panes without disconnecting: cross-pane tab drag-and-drop, a native Tab context menu (`Move to Right/Left Pane`, `Switch to Local Files`, `New Tab`, `Close Tab`), and **Swap Active Tabs** / **Move Tab to Opposite Pane** commands.
  - Added bidirectional `Local ↔ Remote` transfers in either orientation (Local left / Remote right, or Remote left / Local right) via the unified `TransferSelection` command, directional path-bar transfer buttons, drag-and-drop, and `⌘C` / `⌘V`, while keeping `⌘U` and `⌘D` as smart shortcuts.
  - Added independent per-tab sort order and hidden-file visibility (persisted in `session.json` v3), with `Settings → General` hidden-file toggles acting as initial defaults for new tabs.
  - Added a read-only **Editing in another tab** status bar and file-row indicator when a sibling tab on the same server selects a file currently being edited in another live tab.
- **Same-Kind Dual-Pane Transfers: `Local ↔ Local` Copy & `Remote ↔ Remote` Streaming Relay (ADR-0008)**:
  - Added offline `Local ↔ Local` file and recursive directory copy across two local panes (path-bar `→`/`←`, `TransferSelection`, drag-and-drop, `⌘C`/`⌘V`, right-click **Copy to Opposite Pane**, and Command Palette) with streaming planning, `.macsftp-part-*` atomic commits, symlink-aware self-descendant and `(dev, ino)` same-file guards, full conflict handling, metadata preservation, and zero macOS download quarantine tagging.
  - Added `Remote ↔ Remote` client-relayed streaming transfers across two connected remote panes (both cross-server and same-server) with strictly bounded in-memory pipelining (≤ 8 MiB, no local disk staging), ADR-0006 atomic `hardlink`→`rename` commit, destination-scoped residual temp cleanup and pane auto-refresh, same-server channel-budget deadlock prevention and fast limit reporting (`Server Channel Limit Reached`), self-directory / same-file guards, symlink preservation, special-file skipping, cancellation cleanup, and dual-connection retry.
- **Finder-Style "Open With" Submenu**:
  - Added an asynchronous macOS **Open With** submenu to local file and symlink context menus, listing the default app and registered applications with native app icons plus an **Other…** `NSOpenPanel` picker, guarded against stale requests and selection drift.

### Changed

- **Native macOS Modal & Alert Redesign**:
  - Redesigned workspace dialogs, secondary modals, and transfer conflict prompts with native macOS alert styling, and polished secondary/tertiary UI spacing, copy, and controls.
- **Performance & Release Build Optimization**:
  - Scanned pane entries once per frame and sliced visible indices instead of rescanning per row, unified hidden-ID lookup in `TransferStore::visible_jobs`, and enabled thin LTO, single codegen unit, and symbol stripping for release builds.
- **GPUI Kit 1.0.0 & Dependency Security Updates**:
  - Upgraded `gpui-kit` to `1.0.0` using the official standalone GPUI `0.3.0` crate family, removed the obsolete vendored `block` 0.1.6 patch, and updated `serde_json` (`1.0.157`), `ecdsa` (`0.17.1`), and `p521` (`0.14.1`) to resolve `RUSTSEC-2026-0649`, `0650`, `0659`, `0662`, and `0675`.

### Fixed

- Fixed concurrent pooled connection handshakes so authentication and handshake failures fan out to every waiting tab, and handed off pooled handshake prompts when the leader tab closes instead of leaving secondary tabs stuck in `Connecting`.
- Cancelled session tokens synchronously before rejecting pending auth/trust prompts.
- Blocked symlink directory traversal during local downloads.
- Eliminated `active_channels` drift with atomic RAII accounting, reclaimed transfer slots on task panic via `JoinSet` supervision, and guarded late `Running`/`Conflict` events while fixing `RenameAll`.
- Scoped post-transfer directory refreshes by `remote_connection_key` (including failed plan completions) so transfers to one server never refresh same-path directories on another server, and deduplicated concurrent same-server residual temp-file cleanups.
- Hardened modal focus restoration, dual-pane modal priority, `EditConflict` overlay blocking, and explicit `target_tab_id` binding so background prompts never steal focus or target the wrong tab.

## [0.8.0] - 2026-11-29

### Changed

- **macOS Sonoma / Sequoia Apple Native HIG Modernization**:
  - **Color & Theme System**: Adopted authentic macOS Sonoma/Sequoia dark (`#1e1e1e`/`#262626`/`#0a84ff`) and light (`#f5f5f7`/`#ffffff`/`#007aff`) theme palettes, refined contrast tokens, added `text_on_accent`, and aligned control corner radii (`5px` buttons and inputs, `10px` modal sheets).
  - **Tab Bar**: Styled active tabs with Safari-style inset segmented pills (`rounded(5.0px)`, subtle 1px border, chip shadow), centered tabs with 4px gap and 6px padding, and added circular close button hover affordances (`.circular(true)`, 18×18px hit area).
  - **Path Bar**: Highlighted current folder segment with `FontWeight::MEDIUM` and primary text color; ancestor segments rendered in muted text; added rounded hover chips and native `.emphasis(show_hidden_files)` state.
  - **File List & Headers**: Replaced full-width row selection with macOS Finder-style inset rounded pills (`rounded(5.0px)` with 4px container inset); selected row filenames use `FontWeight::MEDIUM`; table headers updated to `FontWeight::MEDIUM` with system accent sort indicator arrows and column hover chips.
  - **Modals & Dialog Sheets**: Standardized modal radius to 10px (`modal_radius`) across Connect, Host Key, Transfer Conflict, Delete Confirmation, Keyboard-Interactive, and Edit modals; elevated dialog titles to `FontWeight::SEMIBOLD` and simplified inner detail panels to 1px bordered surfaces.
  - **Transfer Drawer & Status Bar**: Styled drawer header with `FontWeight::SEMIBOLD`, transfer rows with 5px rounded hover feedback, empty queue with Apple 2-line layout, connection status text with `FontWeight::MEDIUM`, and added an active capsule pill highlight to the Transfers status bar toggle button when open.
  - **Settings UI Redesign**: Modernized General, Editor, and Saved Connections settings into Apple-native grouped rounded cards (`rounded(10.0px)`). Redesigned General settings with a segmented appearance picker and 36×22px switch toggles with 16px knobs. Added SF Pro style icons (`Folder`, `File`, `Server`) and 13px typography with an active pill indicator to the 160px sidebar. Restructured Editor with dedicated cards for File Editor and Editor Associations with 1px border dividers and monospace pattern badges. Structured Saved Connections into clear sections (Server Details, Authentication, Connection Route, Preferences) with 195px list and 112px label column widths to prevent horizontal clipping in narrow windows.
- **Semantic type scale**: Replaced the ad-hoc text sizes with eleven semantic roles (`display`, `brand`, `title`, `heading`, `body`, `body_medium`, `secondary`, `label`, `control`, `mono`, `shortcut`) applied through `Theme::typography`. The scale is now seven steps (11 / 11.375 / 12 / 13 / 15 / 18 / 22); the 14px and 16px steps are gone, page and modal titles share 15px semibold, section titles use 13px semibold, body copy reads at 13px with 1.35 leading, secondary prose at 12px with 1.35, and controls at 11.375px. Hierarchy now varies weight and leading together with size rather than size alone; the system and Menlo font families are unchanged.
- **Spacing scale and denser Settings layout**: Every padding, gap, and margin now comes from the window rem in quarter steps (1.625 / 3.25 / 4.875 / 6.5 / 8.125 / 9.75 / 11.375 / 13 / 16.25 / 19.5 / 26px), documented in `DESIGN.md`. Settings keeps same-group content 3.25–6.5px apart and separates sections by 16.25px; the General and Editor pages pad 16.25px and center a 640px form measure, so 1024, 1280, and 1440px windows gain margin instead of stretching controls. Only groups with several rows keep a card — the appearance segmented control, the File Editor field, and the Troubleshooting buttons now sit directly under their section headers. The sidebar is 176px (fitting “Saved Connections”), profile rows are 48px, and the recent-connections list and breadcrumb pills use scale gaps instead of raw 24/8/2/10/3/1px offsets.
- **Window-size and long-text adaptation**: Below an 820px window the Saved Connections editor stacks its labels above the fields, so the 720×480 minimum window gives long hostnames, usernames, and remote paths the full detail-pane width instead of ~185px fields; auth and route choices wrap under their labels. Long values no longer break their rows: editor rule patterns and app names truncate with the full text in a tooltip (previously they pushed **Remove** out of the card), and file rows and transfer titles now reveal their full truncated name on hover. Window widths at 720, 1024, 1280, and 1440 are captured as visual evidence.
- **Component consistency polish**: The connect form's masked password and key-passphrase fields now use the same 19.5px input as every other field — 5px radius, 11.375px text, 3px focus ring, and the dark canvas-at-30% fill — instead of a taller 26px monospace field with no focus ring. The delete confirmation and keyboard-interactive prompts pad 13px like the other task modals; the profile picker aligns with the field column and uses the 5px row radius; the delete name list takes that radius and its danger badge is derived from the error token; the transfer progress bar starts under its title; and the status-bar dot matches the 8px tab dot.
- **Remote-edit status messages**: Reopening a file whose edited copy is already open now says "Your copy is open. After saving, click Upload Changes." — the same wording as a finished download — instead of a separate "open for editing" message. If the upload cannot be queued, the status now says "The upload couldn't start. Try again." instead of the generic busy message.

## [0.7.1] - 2026-10-26

### Fixed

- **In-tree relative symlinks during download**: Directory downloads containing
  relative symlinks whose resolved targets stay within the destination root
  (including targets navigating via `..`) now succeed without false-positive path
  traversal rejections. Targets pointing outside the destination tree, absolute
  symlinks, empty paths, Windows drive prefixes, and Unicode bidirectional or
  control overrides continue to be strictly rejected.
- **Autonomous reaping of stalled connection attempts**: Connection attempts in
  the connection pool now enforce handshake timeouts across jump-host channel
  opening and peer authentication steps, autonomously timing out and reaping
  stalled background attempts to prevent unbounded attempt leakage.

### Changed

- Upgraded `tokio` to 1.54.1 and `gpui-kit` to 0.8.0.

### Added

- The local and remote panes can be resized by dragging the divider between
  them, so a wide listing or a long local path can get the room it needs.
  The split and the drawer height are remembered per window across restarts.
  A pane never shrinks below the width its path bar needs, and a window too
  narrow for both falls back to an even split.
- **⌘C / ⌘V** work on files: copy a selection in one pane and paste it in the
  other, and the paste is the upload or download that moves it. The paths also
  go on the system clipboard. Pasting into the same pane says why nothing moved
  instead of silently doing nothing.
- **Go to Folder** (⌘⇧G) opens pre-filled with the folder the pane is showing,
  selected, so reaching a sibling directory means editing one segment instead
  of retyping the whole path.
- The connect form's password and key-passphrase fields have a **Show** toggle
  for checking a long or jump-host secret without retyping it.
- Recent connections have a context menu: reconnect, copy the
  `user@host:port` endpoint, or remove that entry.
- Double-clicking (or pressing Enter on, or right-click Open for) a local file
  now hands it to its default application, matching Finder. Remote files keep
  the existing edit-in-temp-copy flow.
- Dragging a row that is part of a multi-selection moves every selected file;
  dropping it on the other pane transfers the whole group in one plan.
- Completed transfer rows gain a **Show in Finder** button that reveals the
  downloaded file; an upload's destination lives on the server and says so
  instead.

### Security

- Stricter input validation across hostnames and known_hosts to prevent CRLF and whitespace injection.
- Rejection of path traversal (`..`), absolute targets, Windows drive prefixes, and Unicode bidirectional formatting (Trojan Source) overrides in symlink resolution and upload planning.
- Deletion and rename protection against root (`/`) and empty paths across local, remote, and edit temporary directories.
- Command and option injection defenses in ProxyCommand expansion and external editor invocation via `/usr/bin/open`.
- JumpHost routing topology verification prior to Keychain updates, and non-truncating file locking with private permissions (`0o600`).
- A downloaded executable (`.command`, `.app`-shaped, or anything the server
  marked `+x`) is now flagged with the macOS quarantine attribute, so the first
  launch asks for confirmation instead of running silently. The download keeps
  the server's permission bits, and nothing else would have marked an SFTP
  download as untrusted. Documents are not quarantined, and neither are
  remote-edit temp copies, which the editor flow opens.

### Performance

- Pipelined upload writer and expanded SFTP read/write window buffers, yielding dramatic throughput improvements (5-6x) for small file batches and high-RTT large file transfers.
- Accelerated transfer drawer indexing, job lookups, and filename sorting with binary search and caching.
- Enabled `TCP_NODELAY` on connected socket streams to eliminate TCP packet stalls.
- Widened SSH channel buffer sizes to prevent packet stall on high-throughput connections.
- Consolidated window refreshes per event batch and deferred off-screen drawer row calculations.

### Fixed

- Opening a socket, FIFO, device or an entry whose metadata could not be read
  reports that it cannot be opened instead of handing it to LaunchServices.
- A finished transfer re-reads the pane that received its files exactly once
  per plan. A plan with many files used to trigger one directory read per
  transferred file.
- A download whose source cannot be named no longer cancels the sources that
  were already queued, and says how many could not be started.
- Removing a recent connection now updates every window's list, not just the
  one the command came from.
- The pane divider follows the pointer from where it was grabbed instead of
  jumping to the pointer's side, keeps tracking after the pointer leaves the
  divider, and draws a single rule instead of doubling the pane border.
- A completed upload no longer offers a **Show in Finder** button that could
  only report that its destination is on the server.

### Changed

- Transfers reuse one SFTP session per plan instead of opening a channel per
  file, open channels in parallel instead of one after another, and keep more
  files in flight (8 per plan, capped per connection so default OpenSSH
  `MaxSessions` still fits). A folder of small files now moves several times
  faster, especially over a high-latency link, and downloads advertise a larger
  SSH window so a single large file is no longer capped at roughly 30 MiB/s on
  a 50 ms link.
- Status-bar messages now expire after six seconds instead of lingering until
  the next action happens to overwrite them.
- Finishing an upload or download now re-reads the pane that received the
  files, so new names appear without pressing ⌘R. The reload keeps the pane's
  selection and scroll position, leaves panes showing other folders alone, and
  covers background tabs so switching back does not show a stale listing.
- Downloading several server files (or a folder) no longer stops at a
  single-file check: multiple sources land side by side in the local folder.
- **Copy Path** now copies the selected entries' own paths, one per line,
  matching Finder; an empty selection still copies the pane's folder. Right
  clicking a file and choosing Copy Path therefore yields
  `/a/b/file.txt` instead of `/a/b`.

## [0.6.0] - 2026-10-19

### Added

- Three-section Settings surface: **General** for appearance, behavior and
  transfer preferences, **Editor** for the external editor and its association
  rules, and **Saved Connections** for profile management.
- Immediate **Confirm before delete**, **Show hidden files**, **Preserve
  modification time** and **Preserve permissions** switches. The delete prompt's
  “Don’t ask again” choice is recoverable from General.
- Keyboard-reachable Settings sections and switches with standard toggle
  semantics (`aria_toggled`, Space/Enter activation).

### Changed

- Transfer metadata preferences apply to new uploads and downloads. Retries keep
  the policy captured by the original plan, and remote-edit uploads always keep
  their timestamp so the conflict baseline stays valid.
- Configuration save errors appear above the active Settings section, so Editor
  and Saved Connections failures are visible instead of being hidden with the
  General form.
- File-table sort indicators use vector arrows, selected rows keep their size
  and modified text readable, and available upload/download actions are
  emphasized in the path bar.
- Recent connections show a server icon, display name and a truncatable
  `user@host:port` endpoint with the full value in a tooltip.
- The transfer drawer uses a centered grabber, and Host Key and Transfer
  Conflict detail rows share an inset information block.

## [0.5.0] - 2026-10-19

### Added

- Pipelined SFTP downloads: 16 in-flight read requests, 256 KiB chunks, a 4 MiB
  channel window, and up to four concurrent transfers per plan (six overall).
- A `●` dirty marker on remote files whose temporary edit copy changed on disk,
  with an Accent-highlighted status bar indicator.
- External editor rules in **Settings → General**, allowing per-glob or per-extension
  routing to specific external applications (`open -a <app>`) with safe fallback to `/usr/bin/open -t`.
- **Compare Changes…** in the remote-change conflict modal, lazy-fetching a fresh
  copy of the remote file and opening a detected system diff tool (`opendiff` or `code --diff`).
- Dedicated `⌘⇧U` shortcut for **Upload Edited File**, preserving `⌘U` for **Upload Selection**.

### Changed

- Process-wide FSEvents monitoring watches saves of the temporary edit copy with
  an 800ms debounce and self-write suppression based on baseline size and mtime.
  Uploading stays strictly explicit: nothing is uploaded until you choose **Upload Edited File** (`⌘⇧U`).
- Expand `copy_file_chunks` buffer from 64 KiB to 256 KiB and configure 16 concurrent writes with a 30s timeout on transfer SFTP sessions.
- Replace recursive glob matching with an iterative single-backtrack matcher for editor rules, preventing exponential backtracking on complex patterns.
- Transfer scheduling runs a download plan's root directory job exclusively before child transfers, preventing destination clearing races.

### Fixed

- Prevent a 4 GiB length wrap in pipelined download chunk calculation and re-request short reads.
- Re-check cancellation after progress flushing in `transfer_planner` to prevent cancelled plans from emitting completion events.
- Ensure retried download plan roots lose destination clearing permissions once child jobs have started.

## [0.4.0] - 2026-10-18

### Added

- Add continuous (Shift-click) and discrete (Command-click or Ctrl-click) multi-selection
  in file panes, matching macOS Finder keyboard-and-mouse selection conventions.
- Replace self-drawn context menus with native AppKit `NSMenu` for both file panes and
  input fields, featuring mouse-following popups, keyboard navigation, item highlighting,
  separators, confirmation ellipsis, and VoiceOver support.
- Complete the macOS application menu bar: provide standard `Edit` actions (Undo, Redo,
  Cut, Copy, Paste, Select All via `MenuItem::os_action`), enrich `File`, `View`, and
  `Window` menus, and dynamically synchronize window titles to the active tab title.
- Add Finder-style type-select to file lists: typing letters on a focused list jumps the
  selection to the first matching entry without filtering out non-matching rows.
- Add Apple-native physical motion and tactile feedback: spring physics animation for the
  transfer drawer (`spring(0.3, 1.0)`), smooth `Presence` entry/exit transitions for modals
  and overlays, progress bar transition easing, and animated activity spinners, with
  automatic degradation when macOS "Reduce Motion" is enabled.
- Add accessibility metadata across the workspace: file rows, headers, and the status bar
  now expose standard `Role::List`, `Role::Button`, and detailed descriptions.
- Add hover tooltips displaying complete error messages for truncated transfer failure details.

### Changed

- Adopt `gpui-kit` as the single unified UI dependency, consolidating GPUI Base components,
  themes, and controls.
- Reorganize the path bar into navigation, breadcrumb, and action clusters with visual
  separators, with higher shrink rates on parent breadcrumbs to protect current-directory tail
  visibility on narrow viewports (§12.1).
- Indent the table header "Name" sort column by `ICON_SIZE + 8px` to align vertically with
  row file names.
- Improve Command Palette and dialog ergonomics: adapt Command Palette height to the window
  viewport to prevent bottom shortcut hint clipping on 480pt short windows, and use standard
  `IconName::Trash` for delete actions.
- Unify elevated surface tokens, shadows, and Settings section title typography.
- Change tab close buttons to reveal only on hover or when active, following Safari conventions.
- Upgrade core runtime and platform dependencies (`tokio`, `aws-lc-rs`, `rustix`, `objc2`).

### Fixed

- Safely recover poisoned locks on transfer channel tracking in `session_actor` without panicking,
  and unify warning logs across retries and cancellations.
- Remove obsolete dead-code variant `TransferPlanState::Running` and correct timestamp conversion
  documentation.
- Ensure selection anchors hidden by active filters do not corrupt subsequent Shift-selection ranges.

## [0.3.0] - 2026-09-20

### Added

- Add one-hop saved-profile jump hosts and explicit OpenSSH-style
  ProxyCommand transports.
- Add multi-round keyboard-interactive and SSH-agent authentication, with an
  optional explicit agent socket for apps launched outside a shell.
- Add RSA-SHA2 client private-key authentication using AWS-LC for signing,
  without enabling the RustCrypto RSA implementation affected by
  RUSTSEC-2023-0071.

### Changed

- Make remote-edit uploads explicit. Saving in the external editor no longer
  triggers a background watcher; users choose **Upload Modified File**, after
  which macSFTP performs the same live remote-snapshot and conflict checks
  before uploading.
- Make **Settings → Profiles** the only place that creates, edits, or deletes
  saved profiles. The Connect dialog now only selects a saved profile or starts
  a temporary connection, with **Manage…** linking to Settings.
- Expose only the real SSH backend from the production SFTP runtime; mock
  actors and constructors now compile only for crate unit tests.
- Remove protocol commands, events, states, and historical implementation
  documents that no longer had production consumers.
- Migrate `profiles.json` to version 5 and remove the never-consumed
  `group_id` placeholder. Profile grouping remains an explicit future product
  decision rather than a dormant persisted field.
- Close the low-level profile-file writer, test-only connection helper, and
  crate-link probe APIs so production callers use the canonical owners.
- Make connection setup cancellation-aware and let runtime shutdown drain
  session tasks within its configured timeout before forcing termination.
- Keep process-wide transfer, residual-temp, and remote-edit events out of the
  Workspace production reducer, and diagnose residual cleanup commands that
  cannot reach a live actor.
- Redesign the Settings profile list with compact two-line rows, endpoint
  truncation, port badges, clearer selection, result counts, and scrolling.

### Fixed

- Preserve the local editable copy and retryable edit session when macSFTP
  cannot read temporary-file metadata before an explicit upload.

## [0.2.1] - 2026-09-13

### Fixed

- Avoid repeated full-directory scans when selecting all files, extending a
  selection, or shrinking a selection in large local and remote directories.
- Replace selection anchors hidden by filtering so later Shift selection does
  not reselect files from the old range.

## [0.2.0] - 2026-08-24

### Changed

- Mid-session disconnects now show the classified cause in the remote pane —
  "Server closed the connection" or "Connection lost" with a network-timeout
  hint — instead of a generic "Disconnected" message, with the same Reconnect
  and Edit actions as before.
- Private-key profiles now express three passphrase states: no passphrase,
  ask every time without storing it, or remember it in the Keychain. The
  profile editor offers the matching policy toggle; previously any typed
  passphrase was always remembered and a saved one could never be removed.
  Existing profiles.json files migrate automatically.

### Fixed

- Hardened profile storage end to end: phased atomic-write failures keep new
  secrets when a rename lands, unsupported file versions enter read-only
  recovery instead of being overwritten, schema violations are reported as
  corrupt rather than silently repaired, deleted profile ids are never
  reused, and concurrent app instances serialize writes through an advisory
  lock instead of clobbering each other's recents and settings.
- Deleting a profile no longer leaves stale links in recent connections or
  restored tabs; remote-edit sessions follow the live connection identity,
  so re-pointing a profile at another host cannot hit an old server's edit
  session.

## [0.1.1] - 2026-08-05

### Changed

- Redesign the delete confirmation dialog with clearer destructive-action
  hierarchy, file and folder previews, concise permanent-delete guidance, and
  responsive sizing in light and dark themes.

## [0.1.0] - 2026-08-01

### Security

- Prevent host-key fingerprints and complete event payloads from reaching logs.
- Replace credential-derived connection-pool hashes with non-secret profile or
  session identities.
- Persist application-owned state with private permissions, durable atomic
  replacement, and write blocking after a corrupt file is detected.
- Treat matching OpenSSH `@revoked` host entries as a hard connection block.

### Added

- Docker-backed successful password-authentication release gate.
- Isolated real macOS Keychain release gate.
- Native GUI release evidence and tag validation policy.
- OpenSSH hashed-host matching for user known_hosts files.
- macOS local-network privacy declaration and a recovery shortcut to the
  matching System Settings pane.

### Changed

- Make the workspace package version the single source for every first-party
  crate, the About surface, and the macOS bundle metadata.
- Rotate diagnostic logs daily with bounded retention and write payload-free
  crash markers.

### Fixed

- Classify macOS local-network privacy denial separately from SSH protocol
  failures and show actionable recovery guidance without exposing raw transport
  errors.
