# ADR-0007: Decoupled dual-pane tabs and position-independent sessions

- **Status:** Accepted
- **Date:** 2026-12-05
- **Scope:** `macsftp-core`, `macsftp-app`, `macsftp-storage`, and `macsftp-sftp` tab/pane state model, session routing, transfers, and session persistence
- **Related:** `docs/architecture.md` §3, §5–8, §11–12; ADR-0001; ADR-0003; ADR-0004

## Context

macSFTP currently couples pane position, filesystem endpoint type, and remote session identity inside a single window-wide `TabState`:

- `macsftp_core::TabState` owns both `local: LocalPaneState` and `remote: RemotePaneState`, a single `ConnectionState`, and a single shared `FileSort`.
- `macsftp_app::workspace::PaneSide` conflates layout position and endpoint kind (`PaneSide::Local` is always left; `PaneSide::Remote` is always right), and `Workspace` holds fixed `local` / `remote` view state and focus handles.
- `macsftp_sftp::runtime::SessionTable` keys browsing actors by `TabId`, so one window tab can attach at most one remote session.
- `StartTransferCommand` and `Workspace::begin_upload` / `begin_download` assume local is always the upload source and remote is always the download source.
- `SessionTabSnapshot` (`session.json` v2) stores a single `(host/port/username, local_path, remote_path)` tuple per tab.

This prevents users from placing a remote server on the left pane, browsing two remote servers or two local folders side by side, rearranging tabs freely across panes without reconnecting, or maintaining independent sort and hidden-file settings per pane tab.

## Decision

### 1. Orthogonal layout slot and endpoint model (`macsftp-core`)

- Separate layout position (`PaneSlot { Left, Right }`) from endpoint backend (`FsSide { Local, Remote }`).
- Replace the paired `TabState` with a single-endpoint `PaneTabState` owned by a stable `TabId`:
  - Top-level monotonic counters `session_epoch: u64` and `local_read_epoch: u64` **live directly on `PaneTabState`** (never inside `RemoteTabState` or `LocalPaneState`) so in-place switching (`Remote -> Local -> Remote` or `Local -> Remote -> Local`) never resets an epoch to `0` and never lets late events match a recycled epoch.
  - `target: PaneTarget` — `Empty` (location launcher), `Local(LocalPaneState)`, or `Remote(Box<RemoteTabState>)`, where `RemoteTabState` holds `RemotePaneState`, `ConnectionState`, `profile_id`, `connection_settings`, `connection_key`, and `restored_target`.
  - Per-tab `sort: FileSort` (with Serde support for v3 persistence), `show_hidden: bool`, `nav: PaneNavHistory`, and `selection: SelectionState`.
- `FsScope::Local` carries `read_epoch: u64` (`FsScope::Local { tab_id, read_epoch }`) so local FS failure/refresh callbacks reject stale completions after an in-place switch.
- `AppState` holds two independent `PaneTabStore` groups (`left` and `right`) plus `focused_slot: PaneSlot`. `TabId` remains unique across both groups (allocated from a single counter) so every remote event, modal, and edit session maps unambiguously to its owning tab regardless of which slot currently hosts it.
- Invariant: neither `left` nor `right` may become empty. Closing the last content tab on either side **must allocate a fresh `TabId`** for the replacement `Empty` launcher tab (never reusing the closed tab's `TabId`, so late events or retried `CloseTab` commands from the old session cannot race with the replacement tab). Similarly, moving the sole tab of a pane to the opposite pane atomically inserts a fresh `Empty` tab (new `TabId`) in the vacated pane, and dragging a pane's sole `Empty` tab to the opposite pane is a no-op.
- Switching an existing tab's endpoint kind in place must fence all in-flight work:
  - `Remote -> Local/Empty`: disconnect/close the remote actor (with async fallback retry if the bounded command channel is full), increment `session_epoch`, clean up the tab's remote-edit sessions, drain expired modals, and clear all tab-bound overlays (`ConnectForm`, `GoToPath`, `InlineEdit`, `DeleteConfirm`, `LargeEditConfirm`, `PendingLinkCheck`).
  - `Local -> Remote/Empty`: increment `local_read_epoch` and clear tab-bound overlays; local directory results and `FsOperationFailed` handlers must verify that the tab is still `PaneTarget::Local` with a matching `local_read_epoch`.

### 2. Session lifecycle bound to `PaneTabState`, decoupled from `PaneSlot`

- Remote browsing sessions remain owned by their `PaneTabState` (`TabId`), not by left/right position.
- Moving a tab to the opposite pane or swapping active tabs moves the `PaneTabState` between `left` and `right` stores without changing `TabId` or `session_epoch`. The live SFTP browsing actor in `SessionTable`, `RemoteEventScope` stale-event guard, pending modals, and `RemoteEditLifecycle` sessions continue uninterrupted without reconnecting.
- Closing a remote tab cancels and releases its browsing actor and cleans up its edit sessions, while transfers already queued in `TransferManager` keep their independent leases.
- Multiple tabs in the same window (or across left and right panes) may connect to the same server simultaneously; `ConnectionManager` pools the underlying physical SSH connection while each remote tab gets its own browsing SFTP actor. Concurrent connection failures on a shared pooled handshake (including `AuthFailed`) must fan out per waiting tab's `RemoteEventScope` so no secondary tab wedges in `Connecting`.
- `SessionCoordinator` must idempotently register a `TabId` whenever `ConnectTab` is sent (not only on tab creation) and release it only once `DisconnectTab` / `CloseTab` is enqueued, ensuring zero leaked actors across in-place endpoint switches or replacement `Empty` tabs.
- Residual temp cleanup (`clean_remote_residual_temps`) deduplicates in-flight `(transfer_id, path)` cleanups across concurrent same-server connections.

### 3. Dual tab bars, chrome, and tab actions (`macsftp-app`)

- The window top chrome becomes a compact titlebar/toolbar (reserving macOS traffic lights, window drag area, and global controls including **Swap Active Tabs**). Below it, the Left and Right panes each render an independent tab bar with a `+` button.
- A fresh window opens with Left = `Local` (default home/local directory) and Right = `Empty` location launcher (offering Local Folder, Recent Connections, Saved Profiles, and Connect). Clicking `+` or pressing `⌘T` opens an `Empty` launcher tab in the focused pane. Any tab can switch between `Local` and `Remote` in place (disconnecting any prior remote session cleanly).
- Phase 1 ships three ways to rearrange sessions across panes:
  1. Native Tab context menu (`Move to Right/Left Pane`, `Switch to Local Files`, `New Tab`, `Close Tab`) and Command Palette: **Move Tab to Opposite Pane** (`MoveTabToOppositePane`);
  2. Top bar button and Command Palette: **Swap Active Tabs** (`SwapActiveTabs`, swaps the active left tab and active right tab);
  3. Dragging a tab (`TabDragPayload`, disabled on a pane's sole `Empty` tab) onto the opposite pane's tab bar.
- Command Palette gating splits `PaletteWhen::FocusedRemoteConnected` (e.g. `UploadEditedFile`) from `PaletteWhen::ActivePairTransferReady` (transfer commands requiring a connected `Local ↔ Remote` pair).
- All tab shortcuts (`⌘T`, `⌘W`, `⌘⇧[`, `⌘⇧]`, and MRU `Ctrl-Tab` switcher) scope strictly to the currently focused `PaneSlot`. `⌘1` and `⌘2` focus `PaneSlot::Left` and `PaneSlot::Right`.
- Status bar displays the focused tab's state, focused selection count, focused remote-edit upload control, and global Transfers drawer toggle. Window title displays `LeftTitle — RightTitle` (omitting `Empty` sides, falling back to app name when both are `Empty`).
- **Dual-pane modal queue & focus stack invariants:**
  - Visible active modal resolution (`HostKey`, `KeyboardInteractive`, `EditConflict`) resolves by priority: focused pane's active tab → opposite pane's active tab (with modal header identifying the target pane/host).
  - Focus transfers to `modal_focus` only when an incoming modal becomes the visible `top_overlay()`; every modal dismiss/submit converges on `restore_focus_after_modal`, keeping focus on the next queued overlay until the stack is empty before returning focus to `focused_slot`.
  - `accept_host_key` / `reject_host_key` address the target tab by `prompt.tab_id` (never `active_tab_mut()`), `OverlayKind::ALL` includes `EditConflict`, and blocking modals guard `Workspace`-scoped tab/pane navigation actions against keystroke leakage.
- **Per-slot UI isolation (preventing GPUI state/ID collisions when both panes hold the same endpoint kind):**
  - Move `empty_scroll`, `empty_scrollbar`, and `selection_anchor` into per-slot `PaneUi` (never shared across left and right).
  - Namespace all pane-internal `ElementId`s, `window.use_keyed_state` keys, `aria_label`s (slot + endpoint kind), and `TextInputTarget` filter variants by `PaneSlot` (`"left"` / `"right"`), never by `FsSide` (`"local"` / `"remote"`) or unprefixed constants.
  - Directory-load scroll resets resolve the slot of `tab_id` and reset only that active slot's scroll handle, never touching background tabs or the opposite slot.
- **Explicit `target_tab_id` / `source_tab_id` binding for overlays, clipboard, and drag-and-drop:**
  - `ConnectForm`, `GoToPathUi`, `InlineEdit`, and `DeleteConfirmState` capture an immutable `target_tab_id: TabId` when opened and resolve against it on submit (aborting safely if the tab was closed), preventing cross-pane mis-targeting if focus shifts.
  - `FileClipboard` and `DragPayload` record `source_tab_id: TabId` and `source_slot: PaneSlot` alongside paths so same-slot drops are no-ops and cross-pane paste/drop validates live endpoints deterministically.
  - Navigation/resolution callbacks (`RemoteEntryResolved`, `open_local_symlink`, `begin_upload`, `begin_download`) take explicit `TabId` arguments rather than reading a single implicit active tab.
- **Same-endpoint same-directory synchronization:**
  - Local file mutations (create/rename/delete) reload all matching `Local` tabs displaying that directory across windows while preserving selection and scroll position.
  - Remote `RemoteDirLoaded` events fan out cloned entries (zero extra SFTP RTT) to any other connected tab matching `(connection_key, path)`, re-sorting by each target tab's own `FileSort` and pruning removed selection paths.
- **Multi-tab same-server remote editing:**
  - `RemoteEditLifecycle` retains its existing single owning `tab_id` and `(connection_key, io_path)` dedup (ADR-0002 / ADR-0005). Reopening an already-edited file from a sibling tab routes the `OpenEditor` notification to `pending.tab_id` (the acting tab), while sibling tabs show a clear read-only "Editing in another tab" indicator.

### 4. Phased transfer semantics (`macsftp-core`, `macsftp-app`, `macsftp-sftp`)

- UI transfer interaction is unified as **source pane → opposite pane**:
  - Primary action `TransferSelection` ("Transfer to Opposite Pane"); path-bar button displays a slot-aligned `→` (left pane) or `←` (right pane) icon with dynamic tooltip/copy (`Upload` / `Download`).
  - Cross-pane drag-and-drop and `⌘C` / `⌘V` copy-paste resolve source and destination from the two active tabs' endpoints rather than fixed sides.
  - `⌘U` (`UploadSelection`) and `⌘D` (`DownloadSelection`) remain as smart-compatibility shortcuts that resolve the `Local` and `Remote` sides automatically when the two active tabs form a `Local ↔ Remote` pair.
- **Phase 1** supports `Local ↔ Remote` transfers in either orientation (Local left / Remote right, or Remote left / Local right), reusing `TransferManager`, `TransferSessionSlot`, and `StartTransferCommand` without altering SFTP transfer scheduling or concurrency invariants.
- When both active tabs are `Local` or both are `Remote` in Phase 1, browsing and single-pane file operations remain fully available, while cross-pane transfer controls are disabled with a clear tooltip and drag/paste reports an explicit status-bar message.
- **Phase 2** will extend `TransferManager` and `StartTransferCommand` for `Local ↔ Local` local copy and `Remote ↔ Remote` client-relayed streaming transfers.

### 5. Per-tab sort and hidden files (`macsftp-core`, `macsftp-app`, `macsftp-storage`)

- `FileSort` and `show_hidden` are stored per `PaneTabState` and follow the tab across panes.
- `config.json`'s `show_local_hidden_files` and `show_remote_hidden_files` (Settings → General) act as initial defaults when a tab becomes `Local` or `Remote`. Toggling hidden files from a pane path bar or `⌘⇧.` mutates only the active tab and does not overwrite global `config.json`.

### 6. Connection-scoped post-transfer directory reload (`macsftp-core`, `macsftp-sftp`, `macsftp-app`)

- Because multiple tabs can be connected to different servers that happen to display the same path (e.g. `/tmp`), `StartTransferCommand`, `TransferPlanSnapshot`, and `TransferPlan` carry `remote_connection_key: Option<ConnectionKey>` (supplied from the connected remote tab at transfer start—including all three `RemoteEditLifecycle` transfer paths: `start_download`, `plan_conflict_compare`, and `build_edit_upload_command`—and echoed on plan creation).
- `reload_panes_for_finished_plan` triggers on every plan terminal transition—including `TransferEvent::Failed(_)` when `TransferStore::just_finished_plan` is set—and scans every tab across both `left` and `right` stores (including inactive tabs), reloading local tabs by path and remote tabs only when both `connection_key` and remote path match, ensuring uploads to Server A never refresh Server B.

### 7. Session persistence v3 (`macsftp-storage`)

- Bump `SessionFile::CURRENT_VERSION` to `3`. `SessionWindowSnapshot` persists `left_pane` and `right_pane` (`SessionPaneGroupSnapshot { active_tab_index, tabs }`), where each `SessionTabSnapshot` records tab kind (`empty` / `local` / `remote`), non-secret connection metadata, current path, `sort`, and `show_hidden`.
- Known legacy `session.json` v1 and v2 files reset cleanly to the default dual-pane state (Left = Local, Right = Empty) on load instead of migrating paired tabs; corrupt JSON and unsupported future versions (`> 3`) preserve the existing corrupt-backup / refuse-silent-overwrite protection (`docs/architecture.md` §11).

## Alternatives considered

- **Detached background session manager independent of tabs.** Rejected: introduces a second lifecycle surface (tabs vs detached sessions) and complicates modal/edit-session ownership when a session has no visible tab. Moving tabs across panes without reconnecting already solves position independence cleanly.
- **Keep a single top tab bar and add per-tab left/right swap.** Rejected: prevents comparing arbitrary pairs of sessions independently (e.g. holding Server A on the left while switching between three local folders or servers on the right).
- **Collapse to a single pane when closing a side's last tab.** Rejected: breaks the dual-pane transfer mental model and adds layout-mode branching across actions, divider math, and focus restoration.
- **Migrate legacy `session.json` v2 tabs into v3.** Rejected: v2 tabs paired one local path and one remote host per tab, creating noisy duplicate local tabs when split; resetting legacy v1/v2 cleanly to default avoids unexpected clutter while keeping v3 schema clean.
- **Ship `Local ↔ Local` and `Remote ↔ Remote` transfers in Phase 1.** Rejected: client-relayed dual-SFTP streaming, dual-lease retry, and local copy executors carry high independent risk and should land cleanly in Phase 2 after the dual-pane state/UI architecture stabilizes.

## Consequences

- `PaneSlot` and `FsSide` no longer alias each other; adding Phase 2 transfer backends requires no further layout or tab-model refactoring.
- Existing `sftp` runtime routing (`SessionTable` keyed by `TabId`), stale-event guards (`RemoteEventScope`), and `ConnectionManager` pooling require minimal changes because `TabId` remains globally unique and stable across pane moves.
- `Workspace` view state, focus handling, menus/palette/keybindings consistency tests, and `session.json` tests require coordinated updates across `core`, `storage`, `app`, and `docs/architecture.md`.
- Phase 1 has landed; this ADR is `Accepted`, and `docs/architecture.md` §3, §5–6, §8–9, §11, and §12 have been updated to match.

## Out of scope

- Phase 2 `Local ↔ Local` and `Remote ↔ Remote` transfer execution engines.
- Single-pane collapse mode or >2 pane splits.
- Dragging tabs between separate OS windows.
- Background browsing sessions that outlive all tabs.

## Revisit when

- Phase 2 begins (`Local ↔ Local` and `Remote ↔ Remote` transfers), requiring `StartTransferCommand` and `TransferJob` to carry dual endpoint connection identities.
- Users request dragging tabs across separate macOS windows (which would require migrating `TabId` / actor ownership between windows' `RuntimeClient` handles).
