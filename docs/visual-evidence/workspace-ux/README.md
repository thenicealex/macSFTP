# Workspace UX visual evidence

The light, dark and recent-connections captures were refreshed on 2026-10-28 through `regenerate_workspace_ux_evidence` (command below), which draws them with gpui's headless Metal renderer: the real scene, text system and rasterizer off-screen, so the refresh is deterministic and needs no screen-recording permission. These images show the app's content view only, without the native window titlebar. The preview state is a temporary configuration directory, an empty `/tmp/test` local folder (the test asserts it is empty) and six generated `example.com` recent connections; no live connection was made. Images are at 2× scale, 1440×960 for a 720×480 logical window. The path bars in them show the cluster rules — navigation, breadcrumb, file actions, transfer — with the 26×22 icon hit areas and the full `/tmp/test` breadcrumb intact. The pipeline turns the reduce-motion flag on so overlay fades are captured settled, keeping the images deterministic.

Three further captures show the visual-craft pass: a classified connection failure (title above a muted message line, next to the single-line empty state), the command palette over the workspace (shared scrim, elevated card) and a two-tab window (the inactive tab without a close button, the active one with it).

The type-select capture shows the accessibility pass: with the local pane focused, typing `b` moves the selection to `beta-report.pdf` and leaves every other row listed — no filter bar appears, because filtering is now an explicit action (⌘F, the menu/palette command or the filter field).

The Settings captures show the three-section surface in both themes: General carries appearance, the delete-confirmation recovery switch, hidden files and transfer metadata preferences; Editor owns the external editor and its association rules; Saved Connections keeps the profile list and editor together. The General form scrolls at 480 pt instead of clipping, and its switches use the Base toggle contract (Tab, Enter/Space and `aria_toggled`) with the project's own track and knob. The sidebar entries are Base buttons, so they take keyboard focus as well as pointer clicks.

The dark-maximized and light form-focus captures remain the original 2026-10-11 native preview captures of those layouts and predate the 2026-10-28 type scale; the headless captures above are the current typography evidence. The 2026-10-23 refresh dropped the first-connection headline and subtitle, so the empty remote pane leads with the Connect button and centers that card (with its recent rows) in the viewport while it fits, and top-aligns it once six rows exceed the pane instead of pushing the first row above the scroll origin.

| Capture | Verified behavior |
| --- | --- |
| [Light, 720×480](light-720x480.jpg) | Compact default transfer drawer, first-connection card centered on its Connect button, draggable pane divider drawn as a single rule, visible footer entry |
| [Dark, 720×480](dark-720x480.jpg) | Theme colors, centered queue guidance and the outward focus ring on the Base connection button |
| [Dark, maximized](dark-wide.jpg) | Resizing retains balanced pane layout and drawer height |
| [Light focus, 720×480](light-focus-720x480.jpg) | Connection shortcut opens the form; Tab moves to Port with a visible focus ring |
| [Recent connections, 720×480](light-recents-scroll-720x480.jpg) | Connect, Tailscale, Local Files and Servers stay pinned while the recent list scrolls to the last of six rows |
| [Failed connection, 720×480](light-failed-connection-720x480.jpg) | A classified error hides the path bar and file header, leads with its title, and keeps the message on a muted second line |
| [Command palette, 720×480](light-palette-720x480.jpg) | The scrim token dims the workspace behind the elevated palette card |
| [Two tabs, 720×480](light-two-tabs-720x480.jpg) | The inactive tab hides its close button; the active tab keeps it |
| [Type-select, 720×480](light-type-select-720x480.jpg) | Typing `b` jumps the selection to the first match; the list stays complete and the filter bar stays hidden |
| [Settings General, 720×480](light-settings-general-720x480.jpg) | Three sections in the sidebar; the behavior switches and the start of the transfer preferences stay visible while the form scrolls instead of clipping |
| [Settings Editor, 720×480](dark-settings-editor-720x480.jpg) | The editor page owns the external-editor field and association rules; dark theme tokens apply to the whole surface |
| [Settings Saved Connections, 720×480](light-settings-saved-connections-720x480.jpg) | At the minimum window Servers opens on the card list; each card shows the route and SSH or Tailscale, and no credential value is rendered |
| [Settings General, dark, 720×480](dark-settings-general-720x480.jpg) | The same switches keep their track/knob contrast on the dark surface |
| [Settings General, 1024×720](light-settings-general-1024x720.jpg) | The 620pt form stays left-aligned beside the sidebar; sections keep 16.25px gaps and single controls sit outside cards |
| [Settings General, 1280×800](light-settings-general-1280x800.jpg) | The form measure does not stretch with the window; extra width stays on the right |
| [Settings General, 1440×900](light-settings-general-1440x900.jpg) | Extra width stays on the right; title and content keep their grouping |
| [Workspace, 1280×800](light-1280x800.jpg) | The shell keeps its fixed chrome and splits the width between the panes; recent rows stay aligned with the Name column |
| [Saved Connections, 1280×800](light-settings-saved-connections-1280x800.jpg) | Above 820pt the list and editor share the surface; the editor returns to its 112px label column beside the fields |
| [Saved Connections, long values, 720×480](light-settings-saved-connections-long-720x480.jpg) | Opening a server replaces the list; the compact editor stacks labels above fields so the host and username keep the detail width, and Back to Servers returns to the list |
| [Editor, long rule, 720×480](light-settings-editor-long-720x480.jpg) | A long pattern and app name ellipsize inside the rule row, keeping **Remove** in place; the full values are available as tooltips |
| [Connect form, 720×480](light-connect-form-720x480.jpg) | The masked password field matches the ordinary fields — height, 5px radius, control type and 3px focus ring — and renders bullets |
| [Connect form route, 720×480](light-connect-form-route-720x480.jpg) | Selecting a Jump Host server shows the read-only route; Cancel and Connect stay visible at the minimum window |
| [Delete confirmation, 720×480](light-delete-confirm-720x480.jpg) | The confirmation lists the selected names; the title wraps instead of truncating a long name |
| [Keyboard-interactive, dark, 720×480](dark-keyboard-interactive-720x480.jpg) | Masked and echoed sign-in fields share the input contract on the dark surface |

Refresh the headless captures with (the test writes PNGs because the renderer hands back RGBA; the committed files are JPEG):

```sh
cargo test -p macsftp-app regenerate_workspace_ux_evidence -- --ignored --nocapture
cd docs/visual-evidence/workspace-ux
for name in light-720x480 dark-720x480 light-recents-scroll-720x480 \
    light-failed-connection-720x480 light-palette-720x480 light-two-tabs-720x480 \
    light-type-select-720x480 light-settings-general-720x480 \
    dark-settings-editor-720x480 light-settings-saved-connections-720x480 \
    dark-settings-general-720x480 light-settings-general-1024x720 \
    light-settings-general-1280x800 light-settings-general-1440x900 \
    light-1280x800 light-settings-saved-connections-1280x800 \
    light-settings-saved-connections-long-720x480 \
    light-settings-editor-long-720x480 \
    light-connect-form-720x480 light-connect-form-route-720x480 \
    light-delete-confirm-720x480 \
    dark-keyboard-interactive-720x480; do
    sips -s format jpeg -s formatOptions high "$name.png" --out "$name.jpg" && rm "$name.png"
done
```

Follow-up captures refreshed the light/dark workspace and recent list after centering queue guidance and reducing recent rows to 30px; the 2026-10-17 passes added the outward focus ring on the connection button, the path bar cluster rules, and the failed-connection, palette and two-tab captures. The accessibility pass added the type-select capture (its own `/tmp/macsftp-type-select` folder, which the capture creates if missing, writes into only while it is empty, and leaves empty afterwards, so it never touches an entry it did not write), refreshed the palette (it gained the sort commands), and pinned the second tab to the `/tmp/test` fixture — a fresh tab opens the home folder, so that capture used to embed this machine's home listing and drift with its timestamps. The 2026-10-18 quality polish pass updated the command palette top padding (48px) and viewport-adaptive height (ensuring the bottom shortcut legend is never clipped at 480pt), replaced the path-bar Delete icon with a trash can icon, aligned the table header 'Name' label with file row names, and gave breadcrumb tail segments shrink protection. Two consecutive regeneration runs are byte-identical. The light form-focus capture remains evidence from the first pass; the form itself is unchanged. The Settings and native-polish pass refreshed every workspace capture because the sort indicator, selected-row secondary text, recent-connection rows and drawer grabber are shared by all of them; the four Settings captures were added in the same run. Native keyboard traversal to the connection button and Enter opening its form were verified after excluding the pane shortcut in its context.

Manual checks also covered the drawer header collapse button, reopening through the footer, ⌘J toggling, opening an empty local folder and its centered message. Automated geometry checks cover empty content in light/dark themes at 720×480 and 1200×800, the connection card centered while its recent rows fit and starting at the viewport top once they do not, the pane divider's ratio driving the split and surviving a resize, and the path bar rules with their breadcrumb in a 360 pt pane; interaction tests cover preserved drawer height and wheel scrolling through recent connections. Unit tests cover the elevation scale order, the scrim range, the two-line error state and the tab close button hover behavior.

The 2026-10-28 typography pass refreshed every capture because semantic text roles replaced the ad-hoc sizes across the shell, file lists, palette, modals and Settings: body 13/1.35, secondary 12/1.35, labels 11/500, titles 15/600, with the 14px and 16px steps removed.

The 2026-10-28 layout pass then normalized spacing to the quarter-rem scale and refreshed every capture again: Settings pads 16.25px, centers a 640px form measure, keeps cards only for multi-row groups, and uses a 176px sidebar with 48px profile rows; the recent-connections list and breadcrumb pills now use scale gaps instead of raw 24/8/2/10/3/1px offsets. Four captures were added at 1024, 1280 and 1440 wide so the form measure and the fixed shell chrome can be compared across widths; 720×480 remains the narrow case. The evidence test resizes the headless window and calls `Window::bounds_changed` before each capture, because the test platform otherwise records the new bounds without relayouting the root view.

The 2026-10-28 adaptation pass added long-value evidence at the minimum window: below 820px the Saved Connections editor stacks labels above fields (side by side would leave ~185px values), so a long host and username keep the full detail width, and at 1280 the same profile shows the editor back in its side-by-side label column; the long editor rule truncates its pattern and app name while **Remove** stays in the card. File rows, transfer titles and editor rule values now expose their full truncated text through tooltips; prose and fingerprints wrap instead of truncating. Type stays at logical points — native macOS desktop apps do not scale with a system text-size setting, so display scaling is the only text-size axis — and the 720×480 minimum, 1024, 1280 and 1440 widths are all covered.

The 2026-10-28 polish pass made the components agree with the documented system: the connect form's password and passphrase fields now use the same 19.5px input as every other field (5px radius, 11.375px control type, 3px focus ring) instead of a 26px mono field with no ring; the delete confirmation and keyboard-interactive prompts pad 13px like the other task modals; the profile picker starts at the field column (96px label + 6.5px gap) and its rows take the 5px control radius; the delete name list uses that radius and its danger badge is the error token at 15% instead of a fixed red; the transfer progress rail starts under its title, and the status-bar dot is 8px like the tab dot. Three captures were added for the connect form and the two prompts.

The 2026-12-30 recovery pass refreshed every capture: a failed remote pane no longer keeps the path bar or file header, and a Jump Host server shows its route on the Connect form without clipping Cancel or Connect at 720×480. Host-key mismatch fingerprints, local Loading files, collapsed transfer text, and conflict Escape deferral are covered by UI tests rather than extra captures.

The same day's second pass pins Connect, Tailscale, Local Files and Servers above the recent list, so scrolling six connections at 720×480 no longer hides Connect. Narrow panes keep the current directory readable and drop the time column before the name. Keyboard selection scrolls the selected row just into view, Page Up/Down steps by the visible rows, and arrow keys end type-select. Compact Settings Escape and import Cancel return to the server list. The delete confirmation lists the selected names. Compact Settings return, keyboard scrolling and the narrow name column are covered by UI tests.

Validation: `bash scripts/check.sh` (1193 tests plus 2 ignored across the workspace), Clippy with `-D warnings`, formatting, architecture isolation and sensitive-log checks passed. These captures document disconnected workspace behavior; live SFTP and active-transfer visuals were outside this layout change.
