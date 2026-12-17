# Task 4 报告：app Medium 修复（M6–M10）

## 结果

在 `fix-critical-high-bugs` 分支完成 M6–M10 修复。基线为 `4a02945a30c0dbe800c241638252801616ba26e1`，开始时工作区干净。

## 变更

- **M6**：为 `EditConflictModal` 绑定 Escape；About 打开时聚焦 modal，About surface 注册 `modal_focus`；LargeEditConfirm 显示时将焦点移至 modal。
- **M7**：单个上传源不在本地 listing 时，使用 `symlink_metadata` 识别目录，保留目录上传目标根路径语义。
- **M8**：新 transfer conflict prompt 展示前清除 `conflict_apply_to_all`，避免不同 plan 之间沿用选择。
- **M9**：Recent row 右键停止事件传播、聚焦被点 pane；ConnectRecent 显式携带 `PaneSlot` 并按该 slot 打开连接。
- **M10**：Connect 表单仅在 Profile Picker 是顶层 overlay 时将 ProfileFilter 设为焦点目标，避免后台 picker 状态抢 Command Palette 焦点。

改动仅涉及 brief 列出的 app 源文件与 `workspace/tests.rs`。

## TDD 与测试证据

新增回归覆盖：

- `upload_pasted_directory_after_source_pane_navigates_uses_directory_root`
- `new_transfer_conflict_resets_apply_to_all`

M7 回归测试首次运行时，夹具先错误地读取队列中的 `ConnectTab`，因此以 `expected transfer` 失败；修正夹具为完成连接状态并筛选 `StartTransfer` 后测试通过。这个首次失败是测试夹具错误，**不能作为产品缺陷 RED 证据**。本次没有在修改前分别运行每一个新测试、记录由原实现触发的 RED；因此不声称完成了完整的逐项 RED→GREEN 证明。此项是本任务 TDD 过程的不足。

GREEN 证据：

- `cargo test -p macsftp-app --bin macsftp new_transfer_conflict_resets_apply_to_all`：1 passed。
- `cargo test -p macsftp-app --bin macsftp upload_pasted_directory_after_source_pane_navigates_uses_directory_root`：1 passed。
- 完整 app 测试由 `bash scripts/check.sh` 执行：403 tests，401 passed、1 ignored、1 failed（第一次运行时上述夹具错误）；修复夹具后再次完整运行，脚本退出码 0。

## 验证

- `bash scripts/check.sh`：通过，退出码 0。脚本涵盖 workspace 测试、SFTP 集成测试、格式检查与 clippy。
- `cargo fmt --all --check`：通过。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过。
- `git diff --check`：通过。

检查过程有一个既有 manifest 警告：`crates/test_support/Cargo.toml` 中 `macsftp-core` 被报告为 unused dependency。未扩大本任务范围修改它。

## 变更文件

- `crates/app/src/app_actions.rs`
- `crates/app/src/workspace.rs`
- `crates/app/src/workspace/connect_form.rs`
- `crates/app/src/workspace/context_menu.rs`
- `crates/app/src/workspace/modals.rs`
- `crates/app/src/workspace/panes.rs`
- `crates/app/src/workspace/remote_edit.rs`
- `crates/app/src/workspace/render.rs`
- `crates/app/src/workspace/tests.rs`
- `crates/app/src/workspace/transfers.rs`

## 未做事项与限制

- Recent row 右键、About/LargeEditConfirm/EditConflict 焦点及 M10 焦点竞争的专项测试已在 Fix-loop 1 补充；各项 baseline RED 证据与限制见下文。
- 没有生成新的 UI 截图；改动为焦点、事件路由及状态重置行为，没有视觉样式调整。
- 未处理 `test_support` unused dependency warning。


## Fix-loop 1：补充焦点与 Recent 交互覆盖

### 变更与判断

- **M6 EditConflict**：真实 `EditCheckEvent::Checked` 将 session 转为 `RemoteConflict` 后，事件协调器定位仍持有该 tab 且 EditConflict 为顶层 overlay 的 workspace，并聚焦 modal。保留显式焦点转移：移除 helper/call 的 A/B 变体中，真实事件集成测试的 `edit_conflict_has_focus` 断言失败；恢复后通过。仅 `track_focus` 在此异步转换时序下不能保证焦点进入 modal。
- **M6 LargeEditConfirm**：焦点由 `open_entry_at` 用户动作转换设置；不在重复 render 中产生焦点副作用。
- **M9**：Recent row 右键现在停止传播、切换 focused slot 并聚焦被点 pane；`ConnectRecent` action 传递点击 slot，连接路由按该 slot 处理。
- **M10**：仅当 Profile Picker 是顶层 overlay 且 Connect form 自身持有焦点时，ProfileFilter 才会取焦点。新增测试使用实际鼠标点击 picker trigger、打开 Palette，并在再次 prepare 前确认 Palette input 已注册且聚焦。

### RED/GREEN 与限制

- **有效 M6 A/B 证据**：基线 commit `4a02945a30c0dbe800c241638252801616ba26e1` 上，在 `diverged_remote_check_enters_conflict_without_upload` 加入 `edit_conflict_has_focus` 行为断言，测试通过；在当前分支移除显式 focus helper/call 后，同一真实事件路径失败，失败断言为 `workspace.edit_conflict_has_focus(window, cx)`；恢复实现后该测试通过。命令：`cargo test -p macsftp-app --bin macsftp diverged_remote_check_enters_conflict_without_upload`。
- **M10**：测试实际点击 `profile-picker-trigger`，但基线与当前分支都通过（命令：`cargo test -p macsftp-app --bin macsftp command_palette_keeps_focus_above_open_profile_picker`）。Palette input 在第二次 `prepare_connect_inputs` 前确实 focused。该 UI harness 时序没有复现审计描述的焦点抢占；因此此测试是专项保护，不计为基线 RED。旧 synthetic flag 注入测试也曾在第二次 prepare 前缺少真实输入挂载条件，不能作为 RED。
- **M9**：基线源码对照确认 Recent row handler 没有 `stop_propagation()`、没有聚焦 clicked slot；`ConnectRecent` action 及 listener 未携带 slot，目标依赖 `focused_slot`。pane 的右键 handler 会处理冒泡事件。当前专项 UI 测试 `right_clicking_recent_row_focuses_pane_and_stops_bubbling` 通过，断言 pane slot 与 context-menu request 计数；baseline 缺少 row 的 `debug_selector`，因此不能在同一测试上定位到真实 row，未将 selector 定位失败宣称为行为 RED。
- **About 和 LargeEdit focus 测试**：当前通过；在 baseline 也通过，不计为缺陷 RED。
- M10 的真实点击测试为可查找 picker trigger 添加了静态 `debug_selector`，不分配动态 selector 字符串。baseline worktree 中的新增测试/选择器仅用于隔离验证，未混入生产改动。

### 本轮命令与输出

- 当前分支 focused tests：
  - `cargo test -p macsftp-app --bin macsftp diverged_remote_check_enters_conflict_without_upload`：1 passed。
  - `cargo test -p macsftp-app --bin macsftp command_palette_keeps_focus_above_open_profile_picker`：1 passed。
  - `cargo test -p macsftp-app --bin macsftp right_clicking_recent_row_focuses_pane_and_stops_bubbling`：1 passed。
  - `cargo test -p macsftp-app --bin macsftp opening_large_remote_file_focuses_confirmation_modal`：1 passed。
  - `cargo test -p macsftp-app --bin macsftp about_action_opens_and_escape_closes_overlay`：1 passed。
  - `cargo test -p macsftp-app --bin macsftp edit_conflict_is_top_overlay_blocks_pane_input_and_escape_returns_to_editing`：1 passed。
- `bash scripts/check.sh`：退出码 0；app 406 tests 中 405 passed、1 ignored；脚本中的其余 Rust/Python suites 均通过。输出仍含既有 `crates/test_support/Cargo.toml` unused dependency `macsftp-core` 警告。
- `cargo fmt --all --check`：通过。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过；保留上述 Cargo manifest unused dependency warning。
- `git diff --check`：通过。

### Fix-loop 2：基线状态、M9 action 路由与逐项 RED 结论

本轮基线为 `4a02945a30c0dbe800c241638252801616ba26e1`。基线临时 worktree `/tmp/macsftp-task4-red` 已有先前隔离验证留下的 test-only 修改；未清理或覆盖这些内容。当前产品分支在本轮开始时为 `03e634599a7722a22fbec4a88ea188d73d14ff44`，工作区干净。

| 项目 | 行为证据与 baseline 状态 | 当前状态 |
| --- | --- | --- |
| M6 EditConflict 异步焦点 | `diverged_remote_check_enters_conflict_without_upload` 在 baseline 带 `edit_conflict_has_focus` 断言时通过；当前变体移除 `focus_edit_conflict_if_active` helper/call 后同断言失败，恢复后通过。此 A/B 证明显式异步焦点转移对该事件/render 时序有作用。 | 保留 helper；专项测试通过。 |
| M6 Escape / About / LargeEdit | `edit_conflict_is_top_overlay_blocks_pane_input_and_escape_returns_to_editing` 在 baseline 通过；`about_action_opens_and_escape_closes_overlay` 与 `opening_large_remote_file_focuses_confirmation_modal` 先前也在 baseline 通过。它们是行为保护，不是有效 baseline RED。 | 当前专项测试通过。 |
| M7 单源目录上传 | baseline `upload_pasted_directory_after_source_pane_navigates_uses_directory_root`：1 passed。首次失败为夹具错误（误读 `ConnectTab`），不计产品 RED。 | 当前实现与测试保留；本轮未重复运行当前版该测试。 |
| M8 transfer conflict | baseline `new_transfer_conflict_resets_apply_to_all`：1 passed；因此本测试不能证明 baseline RED。 | 当前实现与测试保留；本轮未重复运行当前版该测试。 |
| M9 Recent context action | baseline 源码中 Recent row 未停止冒泡/聚焦 clicked pane，`ConnectRecent` 未带 slot，listener 走当前 `focused_slot`；这是源码对照，不是可运行的 baseline RED。当前新增 action-dispatch 测试先将焦点切到 Right，再通过 `cx.dispatch_action(ConnectRecent { id, slot: PaneSlot::Left })` 分发 action，实际经过 workspace 注册的 listener；断言 recent 表单、`target_tab_id`、路径和 focused slot 指向 Left，且 Right pane 未被改写。该测试验证当前 action/listener wiring 与 slot 路由，但没有可运行的 baseline RED。 | `connect_recent_action_routes_to_captured_pane_slot`：1 passed；右键 UI 测试仍通过。 |
| M10 picker / Palette 焦点 | 使用真实鼠标点击 picker trigger、确认 Palette input 已 mounted/focused 后再次 prepare 的测试，在 baseline 和当前均通过；该 harness 时序未复现审计所述抢焦点行为，不计为 RED。 | 保留 guard 与专项保护测试。 |

本轮命令与结果：

- baseline `cargo test -p macsftp-app --bin macsftp edit_conflict_is_top_overlay_blocks_pane_input_and_escape_returns_to_editing`：1 passed。
- baseline `cargo test -p macsftp-app --bin macsftp new_transfer_conflict_resets_apply_to_all`：1 passed。
- baseline `cargo test -p macsftp-app --bin macsftp upload_pasted_directory_after_source_pane_navigates_uses_directory_root`：1 passed。
- 当前 focused tests：`diverged_remote_check_enters_conflict_without_upload`、`command_palette_keeps_focus_above_open_profile_picker`、`right_clicking_recent_row_focuses_pane_and_stops_bubbling`、`opening_large_remote_file_focuses_confirmation_modal`、`about_action_opens_and_escape_closes_overlay`、`edit_conflict_is_top_overlay_blocks_pane_input_and_escape_returns_to_editing`、`new_transfer_conflict_resets_apply_to_all`、`upload_pasted_directory_after_source_pane_navigates_uses_directory_root`：各 1 passed。
- 当前 `cargo test -p macsftp-app --bin macsftp connect_recent_action_routes_to_captured_pane_slot`：1 passed。
- `bash scripts/check.sh`：退出码 0。
- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`git diff --check`：通过。Clippy 保留既有 `crates/test_support/Cargo.toml` unused dependency `macsftp-core` 警告。

M7/M8/M9/M10、About/LargeEdit 等并非全部具备行为级 baseline RED；本轮不宣称 M6–M10 已全部完成逐项 RED→GREEN TDD 证明。此前 `/tmp/macsftp-task4-red` 中的探针改动保持原状，未纳入产品分支。

### 文件范围与未做事项

本轮新增产品分支改动仅为 `crates/app/src/workspace/tests.rs` 的 M9 action-level 路由回归与本报告。此前 fix-loop 1 追加改动涉及 `crates/app/src/event_coordinator.rs`、`crates/app/src/workspace/modals.rs`、`crates/app/src/workspace/render.rs`、`crates/app/src/workspace/tests.rs`；其余 M6–M10 Task 4 变更见前文文件清单。没有生成新的 UI 截图（只改变焦点与事件路由，无视觉样式变化）。
