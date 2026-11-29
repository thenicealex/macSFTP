# ADR-0006: SFTP bastion compatibility and adaptive channel concurrency

- **Status:** Accepted
- **Date:** 2026-11-29
- **Scope:** `macsftp-sftp` SFTP limit negotiation, upload commit fallback, and per-connection channel scheduling
- **Related:** `docs/architecture.md` §7–8, `docs/adr/0004-single-transfer-engine.md`

## Context

Testing against non-OpenSSH SFTP gateways (specifically `CLOUDBILITY-4.14` on `szbl`) exposed four assumptions that held for OpenSSH `sftp-server` but failed against bastion proxies and layered storage:

1. **Tight `max_packet_len` headroom:** `CLOUDBILITY-4.14` advertises `limits@openssh.com` with `max_write_len = 262144` and `max_packet_len = 262161` (17 bytes of headroom). An `SSH_FXP_WRITE` packet adds `21 + handle.len()` bytes of framing, so a `262144`-byte payload exceeds `max_packet_len` and is rejected locally by `russh-sftp` with `Limited("packet exceeds server limit")`.
2. **Advertised `hardlink@openssh.com` returning `OpUnsupported`:** The server advertises `hardlink@openssh.com` in `SSH_FXP_VERSION`, yet returns `StatusCode::OpUnsupported` when `hardlink` is invoked. Failing hard with `"Atomic upload is not supported"` blocks all uploads.
3. **Unbounded channel-open waits on wedged connections:** `open_transfer_raw_sftp` awaited `channel_open_session()` and `request_subsystem("sftp")` without a timeout, hanging indefinitely if the gateway wedged the SSH connection.
4. **Irreversible connection wedge under multi-channel concurrency:** Opening multiple concurrent SFTP transfer channels at once (`MAX_CONCURRENT_PER_PLAN = 8`) wedged the physical SSH connection on `CLOUDBILITY-4.14`. Post-failure backoff alone cannot recover once the underlying SSH connection is wedged, and lowering the per-connection cap below `2` starves all transfers because the active browsing session already holds `1` channel in `SharedConnection::active_channels`.

## Decision

1. **Clamp negotiated chunk size by `max_packet_len` headroom (`crates/sftp/src/pipelined_reader.rs`):**
   - `negotiated_chunk_size` caps `chunk_size` by both the directional limit (`max_read_len` / `max_write_len`, up to `DEFAULT_CHUNK_SIZE`) and `max_packet_len - SFTP_PACKET_OVERHEAD_RESERVE` (512 bytes when `max_packet_len > 512`).
   - Default `russh_sftp::client::Config::max_packet_len` is `262144 + 1024` so servers without `limits@openssh.com` do not self-block on `DEFAULT_CHUNK_SIZE`.
2. **Fall back from `hardlink` to `rename` on `OpUnsupported` (`crates/sftp/src/transfer_job.rs`):**
   - `verify_remote_hardlink` / `verify_remote_hardlink_raw` treat `StatusCode::OpUnsupported` (or `Ok(false)`) as "hardlink unavailable" (`Ok(false)`) rather than a fatal error.
   - `commit_remote_temp` / `commit_remote_temp_raw` fall back to SFTP `rename(temporary, destination)` when `hardlink` is unsupported, and emit `ResidualTempCleared` without an extra `remove` round trip.
3. **Bound transfer channel setup with a timeout (`crates/sftp/src/pipelined_reader.rs`):**
   - Wrap `channel_open_session()` and `request_subsystem(true, "sftp")` in `TRANSFER_CHANNEL_SETUP_TIMEOUT` (15 s), mapping timeouts to retryable `ErrorCode::ChannelClosed`.
4. **Slow-start concurrency with early ceiling cap and backoff (`crates/sftp/src/pool.rs`, `crates/sftp/src/transfer_manager.rs`):**
   - `MIN_CHANNELS_PER_CONNECTION = 2` (1 browsing session + 1 transfer channel) is the invariant lower bound; caps must never drop below 2.
   - `SharedConnection` initializes `max_transfer_channels` to `2` and `transfer_channel_ceiling` to `DEFAULT_MAX_CHANNELS_PER_CONNECTION` (`9`). Successful completions ramp `max_transfer_channels` (`2 -> 4 -> 8 -> 9`) up to `transfer_channel_ceiling`.
   - When `limits@openssh.com` shows tight packet headroom (`max_packet_len > 0 && max_write_len > 0 && max_packet_len < max_write_len + 512`), `cap_transfer_concurrency(2)` locks the ceiling at `2` on the very first transfer channel, preventing multi-channel wedging without touching `vendor-russh`.
   - On concurrency-sensitive failures (`ChannelClosed` / `Unknown` while `active_at_start > 2`), `reduce_transfer_concurrency` halves both `max_transfer_channels` and `transfer_channel_ceiling` (down to `2`), clears cached `idle_sessions` for that plan, and auto-requeues the job up to `MAX_CONCURRENCY_BACKOFF_RETRIES` (2) times.

## Alternatives considered

- **Lower `MAX_CONCURRENT_PER_PLAN` globally for all servers.** Rejected: degrades small-file directory throughput on standard OpenSSH servers (e.g., `zhoulab`) that handle 8 concurrent channels cleanly.
- **Inspect `remote_sshid` by modifying `vendor-russh`.** Rejected: `vendor-russh` is an excluded upstream fork; protocol-level signals (`limits@openssh.com` headroom + adaptive backoff) avoid hardcoding server banners or maintaining extra `vendor-russh` patches.
- **Rely solely on post-failure backoff without slow-start or early cap.** Rejected: `CLOUDBILITY-4.14` wedges the physical SSH connection immediately when 4 channels open at once, so post-failure retries on that same connection cannot recover.

## Consequences

- Standard OpenSSH servers ramp to full concurrency (`9` channels) within the first three completions and keep `hardlink` atomic commits.
- Bastion proxies with tight `max_packet_len`, unsupported `hardlink`, or single-transfer-channel limits complete single-file and batch directory transfers reliably without wedging the connection or starving behind the browsing channel.
- Operational diagnostics: `pipelined_writer` logs `warn!` with the underlying `SftpError` on write failures rather than collapsing all non-`Status` errors into an opaque message.
