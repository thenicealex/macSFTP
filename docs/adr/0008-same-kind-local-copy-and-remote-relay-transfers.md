# ADR-0008: Same-kind `Local ↔ Local` copy and `Remote ↔ Remote` streaming relay transfers

- **Status:** Accepted
- **Date:** 2026-12-05
- **Scope:** `macsftp-core`, `macsftp-storage`, `macsftp-sftp`, `macsftp-ui`, and `macsftp-app` transfer command model, scheduling, execution engines, channel budgeting, and dual-pane transfer UX
- **Related:** `docs/architecture.md` §5, §8, §12; ADR-0004; ADR-0006; ADR-0007

## Context

ADR-0007 decoupled pane layout position (`PaneSlot`) from filesystem endpoint kind (`FsSide`), allowing users to hold two local folders (`Local ↔ Local`) or two remote sessions (`Remote ↔ Remote`, either on different servers or two directories on the same server) side by side. Phase 1 intentionally restricted transfers to `Local ↔ Remote` pairs in either orientation so the dual-pane tab and session architecture could stabilize first.

Leaving same-endpoint pairs read-only forces users to fall back to Finder for local copies or manually download-then-reupload through a temporary local folder for server-to-server transfers, defeating the dual-pane workflow.

## Decision

### 1. Four-state `TransferDirection` and dual-remote command addressing (`macsftp-core`, `macsftp-storage`)

- Extend `TransferDirection` to four variants: `Upload`, `Download`, `LocalCopy`, and `RemoteTransfer`.
- Add `RemoteTransferTarget { tab_id, session_epoch, profile_id, connection_key }` and `StartTransferCommand::destination_remote: Option<RemoteTransferTarget>` (`None` for `Upload` / `Download` / `LocalCopy`, `Some(...)` for `RemoteTransfer`).
- **Endpoint ownership convention:** for `RemoteTransfer`, the top-level `tab_id`, `session_epoch`, and `profile_id` always address the **source** remote tab, while `destination_remote` addresses the **destination** remote tab and `remote_connection_key` carries the **destination** server's `ConnectionKey`. This ensures `reload_panes_for_finished_plan` refreshes only destination-server tabs matching the written directory and never reloads a source-server tab displaying the same path.
- Extend `ResidualTempStore::remote_records_for` to match `TransferDirection::Upload | TransferDirection::RemoteTransfer` so destination `.macsftp-part-*` leftovers from interrupted relays are cleaned up on the destination server upon reconnect.

### 2. Offline `Local ↔ Local` copy engine (`macsftp-sftp`)

- Schedule `LocalCopy` inside the existing process-wide `TransferManager` using `TransferTarget::LocalOnly` and `RetryConnection::LocalOnly`, requiring zero SSH sessions or live connections (works completely offline and survives retries without reconnecting).
- Stream directory traversal on a blocking worker via `plan_local_copy`, publishing the first child immediately and batching subsequent entries (`PLAN_PROGRESS_BATCH_SIZE`), with a **symlink-aware ancestor containment guard** (resolving destination ancestors up to the deepest existing prefix before rejecting `"Cannot Copy Folder Into Itself"`).
- Copy regular files through a sibling `.macsftp-part-<id>` temporary file on the destination volume, flushing and atomically committing via rename, preserving permissions and mtime as best-effort warnings, copying symlinks verbatim without dereferencing, and skipping special files (FIFO/socket/device) with `ErrorCode::UnsupportedFileType`.
- Protect against self-overwrite truncation using Unix `(dev, ino)` identity comparison (`"Source and Destination Are the Same File"` under `OverwriteAll`), while still permitting `Rename` / `AppendCopySuffix` (`file (copy).ext`) in the same folder.
- Restrict macOS `com.apple.quarantine` tagging (`quarantine_completed_download`) strictly to `TransferDirection::Download`, and exclude `LocalCopy` (and `RemoteTransfer`) from `RemoteEditLifecycle` (`advance_edit_sessions`).

### 3. Bounded-memory `Remote ↔ Remote` client-relayed streaming (`macsftp-sftp`)

- Acquire both source and destination `SharedConnection` leases via `RemoteSessionRequest::AcquireTransferConnection` (`TransferTarget::DualRemote { source, destination }`, `RetryConnection::DualRemote`) and plan the source tree via the existing `PlanRemoteDownload` path extended for `RemoteTransfer`.
- On same-server relays (`source_connection_key == destination_connection_key`), reject copying a directory into itself or any normalized descendant during planning (`"Cannot Copy Folder Into Itself"`), and refuse overwriting the identical normalized path (`"Source and Destination Are the Same File"`) while allowing `Rename` / `AppendCopySuffix`.
- Stream regular files directly from a read-tuned source `RawSftpSession` (`TransferDirection::Download` limits) into a write-tuned destination `RawSftpSession` (`TransferDirection::Upload` limits) through a strictly bounded in-memory pipeline (**≤ 8 MiB** in-flight, never staging whole files to local disk or unbounded RAM), handling short reads, throttling progress on write completion, and honouring explicit `CancellationToken` cancellation across both tasks.
- Commit destination temp files (`.name.macsftp-part-<id>`) via ADR-0006 atomic `hardlink` + `unlink` with automatic `OpUnsupported` fallback to `rename`, recording and clearing `ResidualTempRecord` under the destination host's `host_port_string`.
- Reuse idle sessions per plan **per `TransferDirection`** so read sessions and write sessions never crowd each other out; keep the plan-root ordering barrier active for `RemoteTransfer` so directory root preparation finishes before child concurrency begins.
- **Same-server dual-channel deadlock prevention (`SharedConnection::transfer_channel_budget`):**
  - Track `active_transfer_channels: AtomicUsize` separately from `active_channels` so browsing channels are computed exactly (`browsing = active_channels - active_transfer_channels`).
  - Expose `TransferChannelBudget::{Ready, Wait, ExceedsCeiling}`:
    - A same-server `DualRemote` job requires `2` transfer channels (`1` read + `1` write); a cross-server `DualRemote` job requires `1` on each connection.
    - When `active_transfer_channels == 0` and `browsing + needed <= transfer_channel_ceiling`, allow the first relay to bypass initial slow-start (`MIN_CHANNELS_PER_CONNECTION = 2`) instead of deadlocking forever behind two open browsing tabs on the same server.
    - When `browsing + needed > transfer_channel_ceiling` (e.g. a tight bastion with `ceiling = 2`), drain unsatisfiable pending jobs immediately in `fail_unsatisfiable_pending` with a clear retryable `UserFacingError` (`"Server Channel Limit Reached"`) rather than wedging the queue indefinitely.
  - Guard every reservation with RAII `ChannelReservation` so `active_channels` and `active_transfer_channels` remain balanced across normal completion, open failure, and cancellation.

### 4. Unified cross-pane UX with preserved `⌘U` / `⌘D` boundaries (`macsftp-ui`, `macsftp-app`)

- Enable all four active endpoint pairs (`Local → Remote`, `Remote → Local`, `Local → Local`, and connected `Remote → Remote`) across all unified transfer entry points: `TransferSelection`, path-bar directional buttons (`→` / `←` with dynamic tooltips `"Copy to Right/Left Pane"` and `"Transfer to Right/Left Pane"`), cross-pane file drag-and-drop, `⌘C` / `⌘V` copy-paste, native file context menu (`"Copy to Opposite Pane"` / `"Transfer to Opposite Pane"`), and Command Palette (`PaletteWhen::CanTransferBetweenPanes`).
- Keep `UploadSelection` (`⌘U`) and `DownloadSelection` (`⌘D`) strictly scoped to `Local ↔ Remote` pairs so existing shortcut muscle memory never accidentally triggers a local copy or server-to-server relay.
- Multi-source `Remote → Remote` transfers emit one single-source plan per selected remote item (mirroring `Download`), while `LocalCopy` batches all selected local sources into one plan (mirroring `Upload`).
- Render `TransferRow` with `IconName::Copy` (and indeterminate label `"Copying…"`) for `LocalCopy` and `IconName::Transfers` (label `"Transferring…"`) for `RemoteTransfer`.

## Alternatives considered

- **Use OpenSSH `copy-data` SFTP extension for same-server copies.** Rejected for now: `copy-data` is only supported on a subset of servers, works only on a single server (still requiring a client relay for cross-server transfers), and complicates progress/cancellation semantics. Client-relayed streaming works uniformly across every SFTP v3 server and both same-server and cross-server pairs.
- **Stage `Remote ↔ Remote` files to a local temporary directory first.** Rejected: doubles disk I/O, risks exhausting local disk space on large files, leaves sensitive remote payloads on local storage, and adds a second failure/cleanup surface.
- **Build a separate local-copy queue outside `TransferManager`.** Rejected: fragments the Transfer Drawer, conflict modal routing, cancellation tokens, and plan-completion refresh pipeline (`AppEventCoordinator::reload_panes_for_finished_plan`).

## Consequences

- All four dual-pane endpoint combinations share one unified Transfer Drawer, conflict resolution pipeline, cancellation model, and post-transfer directory refresh path.
- Same-server `Remote ↔ Remote` relays consume 2 additional SFTP channels alongside open browsing tabs; servers with `MaxSessions <= 3` and two browsing tabs open will report `"Server Channel Limit Reached"` cleanly instead of hanging.
- Cross-server relay throughput is bounded by the slower side's link and the 8 MiB client relay window, with zero local disk footprint.

## Out of scope

- Server-side `copy-data` fast-path optimization for same-server copies.
- Direct server-to-server (FXP / SSH agent-forwarded `scp`) transfers bypassing the client.
- Move / cut (`⌘X` / `⌘⌥V`) semantics across panes.

## Revisit when

- Users routinely copy multi-gigabyte files on the same server over high-latency/low-bandwidth client links, justifying an opt-in or auto-negotiated `copy-data` SFTP extension fast path.
- Users request cross-pane Move (copy + delete source after verified commit) as an explicit transfer mode.
