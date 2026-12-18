# ADR-0009: Transfer pause/resume with verified byte-offset checkpoints and separate upload/download bandwidth limits

- **Status:** Accepted
- **Date:** 2026-12-17
- **Scope:** `macsftp-core`, `macsftp-storage`, `macsftp-sftp`, `macsftp-ui`, and `macsftp-app` transfer state machine, channel lease reclamation, `.macsftp-part-*` checkpoint verification, asymmetric token-bucket throttling, and Transfer Drawer / Settings UX
- **Related:** `docs/architecture.md` §4–5, §8, §11–12; ADR-0003; ADR-0004; ADR-0006; ADR-0008

## Context

`TransferManager` (ADR-0004, ADR-0008) executes all four transfer directions (`Upload`, `Download`, `LocalCopy`, `RemoteTransfer`) with pipelined I/O and up to 8 concurrent jobs per plan (12 globally). Today, users can only let a transfer run at full line speed or cancel it outright.

This creates two operational gaps for developers and system administrators working against production servers or constrained links:

1. **No non-destructive interruption:** Stopping a large multi-gigabyte file or directory plan discards all partial `.macsftp-part-*` progress and forces a full restart on retry.
2. **No asymmetric bandwidth cap:** Many home, mobile, and office links have significantly lower upload bandwidth than download bandwidth, and production servers often tolerate inbound writes differently from outbound reads. Without separate upload and download caps, pipelined SFTP transfers can saturate uplinks or production NICs without a way to throttle each direction independently on the fly.

At the same time, pause/resume must not violate macSFTP's existing invariants: paused transfers must not hold SSH session channels idle against server `MaxSessions` limits, must never silently splice corrupted data if the source changed while paused, and must not leak orphaned `.macsftp-part-*` files on cancel or exit.

## Decision

### 1. Explicit pause/resume state machine and command/event contract (`macsftp-core`, `macsftp-storage`)

- Extend `TransferPlanState` with `Paused` and `TransferState` with `Paused { bytes_done: u64, bytes_total: Option<u64> }` (with optional transient `Pausing` if UI feedback is needed while an in-flight worker drains its stop signal).
- Define `TransferBandwidthLimits`:
  - `upload_bytes_per_sec: Option<u64>` (`None` = unlimited)
  - `download_bytes_per_sec: Option<u64>` (`None` = unlimited)
- Extend `AppCommand` with:
  - `PauseTransferPlan { plan_id: TransferPlanId }`
  - `ResumeTransferPlan { plan_id: TransferPlanId }`
  - `PauseAllTransfers`
  - `ResumeAllTransfers`
  - `SetTransferBandwidthLimits(TransferBandwidthLimits)`
- Extend `TransferEvent` (routed exclusively through `AppEvent::route()` → `RoutedEvent::Process(ProcessEvent::Transfer(_))`, ADR-0003) with:
  - `PlanPaused { plan_id: TransferPlanId }`
  - `PlanResumed { plan_id: TransferPlanId }`
  - `JobPaused { transfer_id: TransferId, bytes_done: u64, bytes_total: Option<u64> }`
- Keep `TransferStore` reductions strictly O(N) per plan using ID sets and single-pass updates; `PlanPaused` never sets `just_finished_plan` and never triggers `reload_panes_for_finished_plan`.
- Add `#[serde(default)] pub transfer_bandwidth_limits: macsftp_core::TransferBandwidthLimitConfig` (storing `upload_kbps: Option<u64>` and `download_kbps: Option<u64>`) to `AppConfig`, normalized in `AppConfig::sanitize()` so `Some(0)` maps to `None`. Do **not** bump `AppConfig::CURRENT_VERSION`.

### 2. Cooperative pause with immediate channel reclamation (`macsftp-sftp`)

- Distinguish stop intent inside `TransferManager` using a typed stop reason (`StopReason::Cancel` vs. `StopReason::Pause`) paired with the job's existing `CancellationToken`:
  - **`Cancel`** preserves current behavior: deletes the `.macsftp-part-<id>` file (or records a `ResidualTempRecord` if cleanup fails), discards queued children, and emits `TransferPlanCancelled`.
  - **`Pause`** stops in-flight workers, **retains** the `.macsftp-part-<id>` file, moves remaining queued and interrupted jobs for that plan into a `paused_plans` holding map (out of `pending` and `running`), and drops all `TransferChannelLease` and `IdleChannelLease` guards for that plan immediately.
- Dropping channel leases on pause guarantees that `SharedConnection`'s atomic channel accounting (`browsing` / `active_transfers` / `idle_transfers`) returns to zero for paused plans so other tabs and unpaused plans never starve behind a paused queue.
- If a plan is paused while still in `Planning`, pause cancels the active planning task cleanly and marks the plan `Paused` at the planning boundary; resuming restarts planning for unscheduled entries rather than keeping an open SFTP directory handle idle.
- If a paused plan is later cancelled (`CancelTransferPlan`) or the app shuts down, `TransferManager` deletes every retained `.macsftp-part-<id>` checkpoint (falling back to `ResidualTempStore` on failure so no orphan temporary files accumulate).
- Because `.macsftp-part-<id>` is already recorded eagerly in `ResidualTempStore` on creation, a hard crash while paused is already covered by existing next-launch residual cleanup.

### 3. Verified byte-offset resume (`macsftp-sftp`)

- When a regular-file job pauses cleanly after writing data, it records an in-memory `ResumeCheckpoint`:
  - `part_path` (local or remote `.macsftp-part-<id>`),
  - `committed_offset: u64` (highest contiguous flushed byte offset),
  - `source_size: u64`,
  - `source_mtime: Option<Timestamp>` (whole-second mtime captured when the job started).
- On `ResumeTransferPlan`:
  - `TransferManager` re-acquires live connection leases through the existing `RetryConnection` path (`LocalOnly`, single remote, or `DualRemote`), because the original SSH connection may have disconnected or rotated while paused.
  - Before seeking, the worker re-stats both the source file and the `.macsftp-part-<id>` file:
    - **Fast-path resume:** if `source_size` and `source_mtime` match the checkpoint **and** the part file's current length is `>= committed_offset`, truncate the part file to `committed_offset` (handling any unacknowledged pipelined tail writes) and open `PipelinedDownloadReader` / `PipelinedUploadWriter` / `LocalCopy` / `RemoteTransfer` starting at `committed_offset`.
    - **Safe fallback:** if the part file is missing, shorter than `committed_offset`, or the source's `(size, mtime)` changed while paused, discard the stale part file and restart the file from offset `0`. Never append onto a mismatched source.
- Conflict decisions already resolved for a plan (`plan_policies`, `apply_to_all`) remain bound to `TransferPlanId` across pause/resume. If a job was `WaitingForConflictDecision` when paused, pausing resolves no conflict; resuming re-enters the conflict decision cleanly.

### 4. Process-wide dynamic upload/download bandwidth limiter (`macsftp-sftp`)

- Introduce `crates/sftp/src/bandwidth.rs` with a single process-wide `BandwidthLimiter` owned by the Tokio runtime and shared via `Arc` across all `TransferManager` workers.
- `BandwidthLimiter` holds two independent cooperative async token buckets (`upload` and `download`), each backed by an `AtomicU64` rate (`0` = unlimited fast path with zero sleep and zero lock contention) and a mutex-guarded refill state for throttled mode.
- Direction-to-bucket mapping across all four transfer modes:
  - **`Upload`**: charges the `upload` bucket before each chunk write in `PipelinedUploadWriter`.
  - **`Download`**: charges the `download` bucket before each chunk read in `PipelinedDownloadReader`.
  - **`RemoteTransfer`**: client-relayed streaming consumes both inbound and outbound network bandwidth on the Mac, so the source read side (`PipelinedDownloadReader`) charges the `download` bucket and the destination write side (`PipelinedUploadWriter`) charges the `upload` bucket. Because the relay buffer is strictly bounded (<= 8 MiB), effective relay throughput naturally settles at `min(download_cap, upload_cap)` when both are set.
  - **`LocalCopy`**: never throttled (local disk I/O does not consume network bandwidth).
- Every `acquire(direction, bytes, cancel)` call selects against the job's `CancellationToken` so pausing, cancelling, or shutting down interrupts a rate-limit wait immediately rather than stalling until the next token refill.
- `SetTransferBandwidthLimits` updates both atomic rates live; running transfers observe the new caps on their next chunk without restarting.

### 5. Transfer Drawer, Settings, and Command Palette UX (`macsftp-ui`, `macsftp-app`)

- Keep Transfer Drawer as the sole transfer surface (`docs/architecture.md` §12.8):
  - Add per-plan **Pause** / **Resume** icon buttons (with tooltips and accessible labels) alongside Cancel/Retry.
  - Add drawer-header **Pause All** / **Resume All** controls and a compact active-limit indicator when either cap is set (e.g. `↑ 2 MB/s`, `↓ 10 MB/s`, or `↑ 2 MB/s · ↓ 10 MB/s`; clicking opens `Settings → General`).
  - Display `"Paused"` state text with speed/ETA cleared (never showing a frozen stale throughput number) and preserve completed byte progress on the bar.
- Register `PauseAllTransfers` and `ResumeAllTransfers` in `app_actions.rs`, `app_menus.rs`, and `palette_commands.rs` under the existing `app_menus` consistency test.
- Add separate **Upload Limit** and **Download Limit** fields under `Settings → General` transfer preferences (empty or `0` = Unlimited), persisted through `Workspace::finish_config_change` and immediately dispatched to the runtime via `SetTransferBandwidthLimits`.

## Alternatives considered

- **Single shared aggregate bandwidth limit for both upload and download.** Rejected: most residential and office networks have asymmetric uplinks and downlinks; a single aggregate cap forces users to throttle fast downloads just to keep uploads from saturating their uplink. Maintaining two independent token buckets adds minimal complexity while solving the common real-world case cleanly.
- **Keep SSH channels open and simply block worker tasks on a `Notify` when paused.** Rejected: holds server `MaxSessions` slots indefinitely, blocks other tabs or unpaused plans on tight bastions, and fails poorly when a paused laptop sleeps or drops Wi-Fi.
- **Persist pause checkpoints across app restarts (`session.json` / transfer catalog).** Rejected for this ADR: `docs/architecture.md` §1 and §15 explicitly keep cross-launch transfer recovery out of scope because it requires secret/reconnection orchestration and durable catalog migration. In-memory `ResumeCheckpoint` delivers immediate pause/resume value without coupling to cross-launch persistence.
- **Throttle at the TCP/SSH transport layer inside `vendor-russh`.** Rejected: couples rate limiting to vendored SSH internals, would also throttle interactive browsing `READDIR`/`STAT` latency, and complicates maintenance on `russh` upgrades. Chunk-level throttling in `macsftp-sftp` keeps browsing snappy while capping bulk transfers accurately.
- **Hash partial files (SHA-256) before resuming.** Rejected for MVP: SFTP v3 has no universal server-side checksum extension (`check-file` is optional). Checking source `(size, mtime)` plus part-file length matches the established trust boundary of `RemoteEditLifecycle` (`docs/architecture.md` §9) and avoids reading gigabytes back over the wire just to resume.

## Consequences

- Users can pause and resume individual plans or the entire queue without losing multi-gigabyte progress, while immediately freeing SSH channels for browsing or higher-priority transfers.
- Users can cap uploads without slowing down downloads (or vice versa), and adjust either cap live while transfers are running.
- Resuming after a network drop works transparently because `ResumeTransferPlan` re-acquires connections through `RetryConnection`.
- `RemoteTransfer` is bounded by both the download bucket (source read) and the upload bucket (destination write), so its sustained rate reflects the tighter of the two configured limits.
- Known limitation (matching §9): source verification on resume relies on `(size, mtime)` with whole-second resolution; a same-size modification within the same second while paused will not be detected and could be spliced. This limitation must be documented in `docs/architecture.md` §8.
- Bandwidth limiting applies to network SFTP payload bytes (`Upload`, `Download`, `RemoteTransfer`), not SSH framing overhead or `LocalCopy`, so observed wire rate may be slightly above the configured payload cap (~2–5% protocol overhead).

## Out of scope

- Persisting paused transfers or `.macsftp-part-*` checkpoints across application restarts.
- Per-profile or per-job independent bandwidth limits (this ADR provides process-wide upload and download caps).
- Scheduled/time-of-day throttling or automatic pause on battery/metered networks.

## Revisit when

- Cross-launch transfer recovery (`docs/architecture.md` §15) is prioritized, at which point `ResumeCheckpoint` can be serialized into a versioned transfer catalog.
- Users request per-profile bandwidth limits for sensitive production hosts.
- Servers widely support an SFTP checksum extension (`check-file`), enabling cryptographic prefix verification before resuming.
