use std::collections::HashSet;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    AppContext, Context, IntoElement, ParentElement, Role, SharedString, Styled, Window,
    WindowControlArea, div, hsla, prelude::*, px, uniform_list,
};
use macsftp_core::{
    ConnectionState, EntryPath, FsSide, HistoryOp, LocalPath, PaneSlot, PaneTabState, PaneTarget,
    RemotePath, TabId, TransferState,
};
use macsftp_ui::{
    ActiveTheme, Appearance, DragPreview, FileListColumns, FileRowModel, IconName, TextRoleExt,
    connection_status, empty_state, file_row, file_table_header, format_size_label,
    format_timestamp, format_timestamp_date, icon, icon_button, loading_state, tab, text_button,
    text_tooltip,
};

use crate::palette_commands::{keybinding_for, labeled_shortcut};
use crate::resources::{ActiveResources, ActiveTransfers};
use crate::workspace::TextInputTarget;
use crate::workspace::helpers::*;
use crate::workspace::nav::{breadcrumb_display_indices, breadcrumb_segments};
use crate::workspace::overlay::OverlayFade;
use crate::workspace::profiles::SettingsSection;
use crate::workspace::transfer_render::format_bandwidth_limit_badge;
use crate::workspace::{WorkspaceSurface, pane_split, view_state};

/// Left inset of the transparent titlebar reserved for the native macOS
/// traffic lights (`TitlebarOptions::traffic_light_position`).
pub(crate) const TRAFFIC_LIGHT_RESERVE: f32 = 80.0;

/// Payload for a row drag inside a file pane.
///
/// Holds only lightweight metadata captured at drag start so building rows
/// inside `uniform_list` never clones the pane's selection vector or runs a
/// linear membership scan. At drop time the source tab's current selection is
/// resolved lazily via [`Self::resolve_paths`]. `path` is the row the gesture
/// started on (for single-row previews and unselected drags), and
/// `source_tab_id` / `source_slot` identify the origin so same-slot drops are
/// no-ops and cross-pane drops validate live endpoints.
#[derive(Clone, Debug)]
pub(crate) struct DragPayload {
    pub(crate) source_tab_id: TabId,
    pub(crate) source_slot: PaneSlot,
    pub(crate) source_side: FsSide,
    pub(crate) path: EntryPath,
    pub(crate) item_count: usize,
}

impl DragPayload {
    /// Build the payload for dragging `path` out of `source_slot`'s active tab.
    ///
    /// The selection expands only when the grabbed row is part of it. Dragging
    /// an unselected row while something else is selected moves just that row,
    /// which is what a user aiming at one file expects.
    pub(crate) fn new(
        source_tab_id: TabId,
        source_slot: PaneSlot,
        source_side: FsSide,
        path: EntryPath,
        is_selected: bool,
        selected_len: usize,
    ) -> Self {
        let item_count = if is_selected && selected_len > 0 {
            selected_len
        } else {
            1
        };
        Self {
            source_tab_id,
            source_slot,
            source_side,
            path,
            item_count,
        }
    }

    /// Resolve the dragged entry paths lazily from the source tab's selection.
    pub(crate) fn resolve_paths(&self, selection: &[EntryPath]) -> Vec<EntryPath> {
        if selection.contains(&self.path) && !selection.is_empty() {
            selection
                .iter()
                .filter(|candidate| {
                    matches!(
                        (self.source_side, candidate),
                        (FsSide::Local, EntryPath::Local(_))
                            | (FsSide::Remote, EntryPath::Remote(_))
                    )
                })
                .cloned()
                .collect()
        } else {
            vec![self.path.clone()]
        }
    }

    /// The local paths a drop on a remote (or local) pane transfers.
    pub(crate) fn local_sources(&self, selection: &[EntryPath]) -> Vec<LocalPath> {
        self.resolve_paths(selection)
            .into_iter()
            .filter_map(|path| match path {
                EntryPath::Local(local) => Some(local),
                EntryPath::Remote(_) => None,
            })
            .collect()
    }

    /// The remote paths a drop on a local (or remote) pane transfers.
    pub(crate) fn remote_sources(&self, selection: &[EntryPath]) -> Vec<RemotePath> {
        self.resolve_paths(selection)
            .into_iter()
            .filter_map(|path| match path {
                EntryPath::Remote(remote) => Some(remote),
                EntryPath::Local(_) => None,
            })
            .collect()
    }
}

/// Payload for dragging a tab across the left and right pane tab bars.
///
/// Separate from [`DragPayload`] (file-row drag) so file drops and tab drops
/// never collide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabDragPayload {
    pub(crate) tab_id: TabId,
    pub(crate) source_slot: PaneSlot,
    pub(crate) title: SharedString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowTransferPillTone {
    Accent,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowTransferPill {
    pub(crate) label: SharedString,
    pub(crate) tone: WindowTransferPillTone,
    pub(crate) tooltip: SharedString,
}

/// Compact transfer/bandwidth summary for the top window toolbar.
///
/// Shown only when the transfer drawer is collapsed and there is live transfer
/// activity, a failed transfer, or an active bandwidth limit, so the idle
/// titlebar stays uncluttered.
pub(crate) fn window_chrome_transfer_pill(
    active_count: usize,
    paused_count: usize,
    queued_count: usize,
    failed_count: usize,
    waiting_count: usize,
    speed_bps: Option<f64>,
    limit_badge: Option<SharedString>,
) -> Option<WindowTransferPill> {
    let base_tooltip = labeled_shortcut("Show Transfers", "ShowTransferDrawer");
    let tooltip_with_limit = |limit: Option<&SharedString>| -> SharedString {
        match limit {
            Some(limit) => format!("{base_tooltip} · Speed limit {limit}").into(),
            None => base_tooltip.clone().into(),
        }
    };

    if waiting_count > 0 {
        let label = if waiting_count == 1 {
            "Needs choice".to_string()
        } else {
            format!("{waiting_count} need choice")
        };
        return Some(WindowTransferPill {
            label: label.into(),
            tone: WindowTransferPillTone::Warning,
            tooltip: tooltip_with_limit(limit_badge.as_ref()),
        });
    }
    let active_without_waiting = active_count.saturating_sub(waiting_count);
    if active_without_waiting > 0 {
        let mut label = match speed_bps {
            Some(bps) => format!(
                "{} · {active_without_waiting} active",
                crate::rate_sampler::format_speed(Some(bps))
            ),
            None => format!("{active_without_waiting} active"),
        };
        if failed_count > 0 {
            label.push_str(&format!(" · {failed_count} failed"));
        }
        return Some(WindowTransferPill {
            label: label.into(),
            tone: if failed_count > 0 {
                WindowTransferPillTone::Error
            } else {
                WindowTransferPillTone::Accent
            },
            tooltip: tooltip_with_limit(limit_badge.as_ref()),
        });
    }
    if failed_count > 0 {
        return Some(WindowTransferPill {
            label: format!("{failed_count} failed").into(),
            tone: WindowTransferPillTone::Error,
            tooltip: tooltip_with_limit(limit_badge.as_ref()),
        });
    }
    if paused_count > 0 {
        return Some(WindowTransferPill {
            label: format!("{paused_count} paused").into(),
            tone: WindowTransferPillTone::Warning,
            tooltip: tooltip_with_limit(limit_badge.as_ref()),
        });
    }
    if queued_count > 0 {
        return Some(WindowTransferPill {
            label: format!("{queued_count} queued").into(),
            tone: WindowTransferPillTone::Accent,
            tooltip: tooltip_with_limit(limit_badge.as_ref()),
        });
    }
    limit_badge.map(|limit| WindowTransferPill {
        tooltip: format!("{base_tooltip} · Speed limit {limit}").into(),
        label: limit,
        tone: WindowTransferPillTone::Accent,
    })
}

fn tab_status_indicator(
    tab_state: &PaneTabState,
    theme: &macsftp_ui::Theme,
) -> (gpui_kit::Hsla, SharedString) {
    match &tab_state.target {
        PaneTarget::Empty => (theme.colors.text_muted, SharedString::from("New Tab")),
        PaneTarget::Local(_) => (theme.colors.accent, SharedString::from("Local")),
        PaneTarget::Remote(remote) => connection_status(&remote.connection, theme),
    }
}

impl crate::workspace::Workspace {
    /// Native window title (§12.7): `LeftTitle — RightTitle`, omitting `Empty`
    /// sides and falling back to the app name when both active tabs are empty.
    pub(crate) fn window_title(&self) -> String {
        let title_for = |slot: PaneSlot| {
            self.active_tab(slot).and_then(|tab_state| {
                if matches!(tab_state.target, PaneTarget::Empty) || tab_state.title.is_empty() {
                    None
                } else {
                    Some(tab_state.title.as_str())
                }
            })
        };
        match (title_for(PaneSlot::Left), title_for(PaneSlot::Right)) {
            (Some(left), Some(right)) => format!("{left} — {right}"),
            (Some(title), None) | (None, Some(title)) => title.to_string(),
            (None, None) => crate::APP_NAME.to_string(),
        }
    }

    /// Push [`Self::window_title`] to the platform when it changed. Comparing
    /// against the platform title keeps unrelated renders free of AppKit work.
    pub(crate) fn sync_window_title(&self, window: &mut Window) {
        let title = self.window_title();
        if window.window_title() != title {
            window.set_window_title(&title);
        }
    }

    /// Compact window titlebar chrome: reserves native traffic lights, acts as
    /// the window drag strip, and hosts window-wide actions (optional transfer
    /// summary pill when drawer is collapsed, Command Palette trigger, Compare
    /// Selected Files, Swap Active Tabs, Servers, Settings).
    pub(crate) fn render_window_chrome(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let palette_shortcut = keybinding_for("OpenCommandPalette");
        let can_compare = self.can_compare_selected_files();
        let can_switch_surface = self.can_switch_surface(cx);
        let (pill_bg, pill_hover_bg, pill_active_bg, pill_border, kbd_bg, kbd_border) =
            match theme.appearance {
                Appearance::Dark => (
                    hsla(0.0, 0.0, 1.0, 0.055),
                    hsla(0.0, 0.0, 1.0, 0.09),
                    hsla(0.0, 0.0, 1.0, 0.12),
                    hsla(0.0, 0.0, 1.0, 0.09),
                    hsla(0.0, 0.0, 1.0, 0.07),
                    hsla(0.0, 0.0, 1.0, 0.11),
                ),
                Appearance::Light => (
                    hsla(0.0, 0.0, 0.0, 0.045),
                    hsla(0.0, 0.0, 0.0, 0.075),
                    hsla(0.0, 0.0, 0.0, 0.105),
                    hsla(0.0, 0.0, 0.0, 0.08),
                    hsla(0.0, 0.0, 0.0, 0.05),
                    hsla(0.0, 0.0, 0.0, 0.09),
                ),
            };

        let transfer_pill = if !self.transfer_drawer.open {
            let summary = cx.transfers().summary_counts();
            let speed_bps = if summary.active > 0 {
                let mut running = Vec::new();
                cx.transfers().for_each_visible_job(|job| {
                    if let TransferState::Running {
                        bytes_done,
                        bytes_total,
                        ..
                    } = &job.state
                    {
                        running.push((job.id, *bytes_done, *bytes_total));
                    }
                });
                if running.is_empty() {
                    None
                } else {
                    cx.rates()
                        .aggregate(&running, std::time::Instant::now())
                        .speed_bps
                }
            } else {
                None
            };
            let limit_badge = format_bandwidth_limit_badge(
                cx.resources().config.config().transfer_bandwidth_limits,
            );
            window_chrome_transfer_pill(
                summary.active,
                summary.paused,
                summary.queued,
                summary.failed,
                cx.transfers().pending_conflicts.len(),
                speed_bps,
                limit_badge,
            )
        } else {
            None
        };

        div()
            .id("window-chrome")
            .debug_selector(|| "window-chrome".into())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(theme.sizes.tab_bar_height)
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(theme.colors.border)
            // Transparent-titlebar mode: the whole strip drags the window;
            // controls paint above this hitbox and keep their clicks.
            .window_control_area(WindowControlArea::Drag)
            .child(
                // Keep zero padding on both outer flex_1() slots so Taffy
                // distributes identical widths to left and right, keeping the
                // centered Command Palette pill aligned with window_width / 2.
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(div().w(px(TRAFFIC_LIGHT_RESERVE)).flex_none())
                    .when_some(transfer_pill, |left, pill| {
                        let tone_color = match pill.tone {
                            WindowTransferPillTone::Accent => theme.colors.accent,
                            WindowTransferPillTone::Warning => theme.colors.warning,
                            WindowTransferPillTone::Error => theme.colors.error,
                        };
                        left.child(
                            div()
                                .id("window-transfer-pill")
                                .debug_selector(|| "window-transfer-pill".into())
                                .flex()
                                .flex_initial()
                                .min_w_0()
                                .max_w(px(180.0))
                                .items_center()
                                .gap(px(5.0))
                                .h(px(22.0))
                                .px(px(8.0))
                                .rounded_md()
                                .bg(theme.colors.background)
                                .border_1()
                                .border_color(theme.colors.border)
                                .hover(|style| style.bg(theme.colors.element_hover))
                                .active(|style| style.bg(theme.colors.element_active))
                                .cursor_pointer()
                                .tooltip(text_tooltip(pill.tooltip))
                                .on_click(cx.listener(|workspace, _event, _window, cx| {
                                    workspace.transfer_drawer.open = true;
                                    cx.notify();
                                }))
                                .child(icon(IconName::Transfers, tone_color))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_role(&theme, theme.typography.label)
                                        .text_color(tone_color)
                                        .child(pill.label),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .id("window-command-palette-trigger")
                    .debug_selector(|| "window-command-palette-trigger".into())
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(22.0))
                    .w(px(236.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(pill_bg)
                    .border_1()
                    .border_color(pill_border)
                    .hover(move |style| style.bg(pill_hover_bg))
                    .active(move |style| style.bg(pill_active_bg))
                    .cursor_pointer()
                    .tooltip(text_tooltip(labeled_shortcut(
                        "Command Palette",
                        "OpenCommandPalette",
                    )))
                    .on_click(cx.listener(|workspace, _event, window, cx| {
                        workspace.open_command_palette(window, cx);
                    }))
                    .child(
                        icon(IconName::Search, theme.colors.text_muted)
                            .w(px(12.0))
                            .h(px(12.0)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.text_muted)
                            .child("Find an Action…"),
                    )
                    .when_some(palette_shortcut, |pill, shortcut| {
                        pill.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .h(px(16.0))
                                .px(px(5.0))
                                .rounded(px(4.0))
                                .bg(kbd_bg)
                                .border_1()
                                .border_color(kbd_border)
                                .text_role(&theme, theme.typography.shortcut)
                                .text_color(theme.colors.text_muted)
                                .child(shortcut),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| "window-compare-files".into())
                            .child(
                                icon_button(
                                    "window-compare-files",
                                    IconName::Compare,
                                    labeled_shortcut(
                                        "Compare Selected Files",
                                        "CompareSelectedFiles",
                                    ),
                                )
                                .disabled(!can_compare)
                                .on_click(cx.listener(
                                    |workspace, _event, window, cx| {
                                        workspace.compare_selected_files(window, cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| "swap-active-tabs".into())
                            .child(
                                icon_button(
                                    "swap-active-tabs",
                                    IconName::Transfers,
                                    "Swap Active Tabs",
                                )
                                .on_click(cx.listener(
                                    |workspace, _event, window, cx| {
                                        workspace.swap_active_tabs(window, cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.0))
                            .h(px(14.0))
                            .mx(px(4.0))
                            .bg(theme.colors.border)
                            .debug_selector(|| "window-chrome-separator".into()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| "window-profiles".into())
                            .child(
                                icon_button(
                                    "window-profiles",
                                    IconName::Server,
                                    labeled_shortcut("Manage Servers", "OpenProfiles"),
                                )
                                .disabled(!can_switch_surface)
                                .on_click(cx.listener(
                                    |workspace, _event, window, cx| {
                                        if workspace.can_switch_surface(cx) {
                                            workspace.modal_inputs.about_open = false;
                                            workspace.surface = WorkspaceSurface::Settings;
                                            workspace.set_settings_section(
                                                SettingsSection::Profiles,
                                                cx,
                                            );
                                            workspace.workspace_focus.focus(window, cx);
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| "window-settings".into())
                            .child(
                                icon_button(
                                    "window-settings",
                                    IconName::Sliders,
                                    labeled_shortcut("Settings", "OpenSettings"),
                                )
                                .disabled(!can_switch_surface)
                                .on_click(cx.listener(
                                    |workspace, _event, window, cx| {
                                        if workspace.can_switch_surface(cx) {
                                            workspace.modal_inputs.about_open = false;
                                            workspace.surface = WorkspaceSurface::Settings;
                                            workspace.settings.section = SettingsSection::General;
                                            workspace.workspace_focus.focus(window, cx);
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    )
                    .child(div().w(px(6.0)).flex_none()),
            )
            // The window's top edge catches the light (§12.5). The hairline
            // paints over the first pixel row and is taken out of the flex
            // flow, so the frozen chrome height keeps its geometry.
            .child(
                div()
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .w_full()
                    .h(px(1.0))
                    .bg(theme.chrome_highlight()),
            )
    }

    /// Independent tab strip for one pane slot (`Left` or `Right`).
    pub(crate) fn render_pane_tab_bar(
        &self,
        slot: PaneSlot,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let slot_tag = slot.as_str();
        let pane_store = self.state.pane(slot);
        let active_tab_id = pane_store.active_tab_id();
        let tab_count = pane_store.tabs().len();
        let drop_background = theme.colors.element_selected;
        let drop_accent = theme.colors.accent;

        let tabs = pane_store.tabs().iter().map(|tab_state| {
            let tab_id = tab_state.id;
            let title: SharedString = tab_state.title.clone().into();
            let (status_color, status_label) = tab_status_indicator(tab_state, &theme);
            let is_active = active_tab_id == Some(tab_id);
            let is_sole_empty = tab_count == 1 && tab_state.is_empty();
            let drag_payload = TabDragPayload {
                tab_id,
                source_slot: slot,
                title: title.clone(),
            };
            div()
                .id(("pane-tab-drag", tab_id.0))
                .debug_selector(move || {
                    if is_active {
                        format!("pane-active-tab-{slot_tag}")
                    } else {
                        format!("pane-tab-{}", tab_id.0)
                    }
                })
                .flex_none()
                .when(!is_sole_empty, |wrapper| {
                    wrapper.on_drag(drag_payload, |value: &TabDragPayload, _, _, cx| {
                        cx.new(|_| DragPreview {
                            label: value.title.clone(),
                        })
                    })
                })
                .child(
                    tab(
                        ("tab", tab_id.0),
                        title,
                        status_color,
                        status_label,
                        // The hover group is derived from the tab id so the close button
                        // appears only while the pointer is on this tab.
                        format!("tab-{}", tab_id.0),
                    )
                    .active(is_active)
                    .on_activate(cx.listener(move |workspace, _event, window, cx| {
                        workspace.activate_tab_in(slot, tab_id, window, cx);
                    }))
                    .on_close(cx.listener(move |workspace, _event, window, cx| {
                        workspace.close_tab_by_id(tab_id, window, cx);
                    }))
                    .on_secondary_click(cx.listener(
                        move |workspace, event: &gpui_kit::MouseUpEvent, window, cx| {
                            workspace.show_tab_context_menu(
                                slot,
                                tab_id,
                                event.position,
                                window,
                                cx,
                            );
                        },
                    )),
                )
        });

        div()
            .id(SharedString::from(format!("pane-tab-bar-{slot_tag}")))
            .debug_selector(move || format!("pane-tab-bar-{slot_tag}"))
            .flex()
            .flex_none()
            .min_w_0()
            .w_full()
            .items_center()
            .h(theme.sizes.tab_bar_height)
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(theme.colors.border)
            .drag_over::<TabDragPayload>(move |style, payload, _window, _cx| {
                if payload.source_slot != slot {
                    style
                        .bg(drop_background)
                        .border_b_2()
                        .border_color(drop_accent)
                } else {
                    style
                }
            })
            .on_drop(
                cx.listener(move |workspace, payload: &TabDragPayload, window, cx| {
                    if payload.source_slot == slot {
                        return;
                    }
                    workspace.move_tab_to_slot(payload.tab_id, slot, window, cx);
                }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("pane-tab-strip-{slot_tag}")))
                    .debug_selector(move || format!("pane-tab-strip-{slot_tag}"))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .overflow_x_scroll()
                    .scrollbar_width(px(0.0))
                    .children(tabs),
            )
            .child(
                div()
                    .px_1()
                    .flex_none()
                    .flex()
                    .items_center()
                    .debug_selector(move || format!("new-tab-{slot_tag}"))
                    .child(
                        icon_button(
                            SharedString::from(format!("new-tab-{slot_tag}")),
                            IconName::Plus,
                            labeled_shortcut("New Tab", "NewTab"),
                        )
                        .on_click(cx.listener(
                            move |workspace, _event, window, cx| {
                                workspace.open_new_tab_in(slot, window, cx);
                            },
                        )),
                    ),
            )
    }

    /// Elevated MRU list for ctrl-tab scoped to the focused pane. Confirm with
    /// Enter; Esc cancels (no key-up required).
    pub(crate) fn render_tab_switcher(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample("tab-switcher", self.tab_switcher.open, window, cx);
        let focused_slot = self.state.focused_slot;
        let recent_tabs = self.state.pane(focused_slot).recent_tabs();
        if !self.tab_switcher.open || recent_tabs.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let selected = self.tab_switcher.index.min(recent_tabs.len() - 1);
        let switcher_heading = match focused_slot {
            PaneSlot::Left => "Switch Left Tabs",
            PaneSlot::Right => "Switch Right Tabs",
        };

        let rows = recent_tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab_id)| {
                let tab_state = self.state.find_tab(*tab_id)?;
                let (status_color, status_label) = tab_status_indicator(tab_state, &theme);
                let title: SharedString = tab_state.title.clone().into();
                let is_selected = index == selected;
                let background = if is_selected {
                    theme.colors.element_selected
                } else {
                    theme.colors.elevated_surface
                };
                let hover_background = theme.colors.element_hover;
                let tab_id = *tab_id;

                Some(
                    div()
                        .id(("tab-switcher-row", tab_id.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .border_l_2()
                        .border_color(if is_selected {
                            theme.colors.accent
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .rounded(theme.sizes.button_radius)
                        .bg(background)
                        .when(!is_selected, |row| {
                            row.hover(move |style| style.bg(hover_background))
                        })
                        .on_click(cx.listener(move |workspace, _event, window, cx| {
                            // Click selects that tab immediately (same as Enter on that row).
                            workspace.tab_switcher.index = index;
                            workspace.confirm_tab_switcher(window, cx);
                        }))
                        .child(
                            div()
                                .size(px(8.0))
                                .rounded_full()
                                .bg(status_color)
                                .flex_none(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_role(&theme, theme.typography.body)
                                .text_color(theme.colors.text)
                                .child(title),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(status_label),
                        ),
                )
            })
            .collect::<Vec<_>>();

        Some(
            div()
                .id("tab-switcher-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p(px(16.0))
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .child(
                    div()
                        .key_context("TabSwitcher")
                        .track_focus(&self.modal_focus)
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .w_full()
                        .max_w(px(400.0))
                        .max_h(px(380.0))
                        .p(px(16.0))
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .rounded(theme.sizes.modal_radius)
                        .shadow(theme.shadow_popover())
                        .child(
                            div()
                                .pb(px(12.0))
                                .border_b_1()
                                .border_color(theme.colors.border)
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child(switcher_heading),
                        )
                        .child({
                            let scrollbar = macsftp_ui::Scrollbar::vertical(
                                "tab-switcher-scrollbar",
                                self.tab_switcher_scroll().clone(),
                                self.tab_switcher_scrollbar(),
                                window,
                                cx,
                            );
                            div()
                                .relative()
                                .min_h_0()
                                .max_h(px(300.0))
                                .child(
                                    div()
                                        .id("tab-switcher-list")
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .min_h_0()
                                        .max_h(px(300.0))
                                        .overflow_y_scroll()
                                        .scrollbar_width(px(0.0))
                                        .track_scroll(self.tab_switcher_scroll())
                                        .children(rows),
                                )
                                .child(scrollbar)
                        }),
                )
                .into_any_element(),
        )
    }

    /// The divider between the two panes, with its drag behavior.
    pub(crate) fn render_pane_divider(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let divider = crate::workspace::panes::render_pane_divider(&theme);
        divider.on_mouse_down(
            gpui_kit::MouseButton::Left,
            cx.listener(
                move |workspace, event: &gpui_kit::MouseDownEvent, window, cx| {
                    // The divider's own position at grab time, not the
                    // pointer's: the pointer can sit anywhere inside the
                    // divider's box, and anchoring on the pointer would
                    // make the divider jump sideways on the first move.
                    let divider_x = workspace
                        .divider_position(window, cx)
                        .unwrap_or(event.position.x);
                    workspace.pane_split_drag = Some(view_state::PaneSplitDrag {
                        start_x: divider_x,
                        pointer_x: event.position.x,
                    });
                    // No `set_active_drag_cursor_style`: this is not a GPUI drag
                    // (the divider tracks plain mouse moves, see
                    // `apply_pane_divider_drag`), so that call would be a no-op.
                    // The content row carries the resize cursor while a drag is
                    // in flight instead.
                    let _ = window;
                    cx.notify();
                },
            ),
        )
    }

    /// Apply the in-flight pane divider drag to the split.
    ///
    /// This lives on the whole content row rather than on the divider itself:
    /// drag events are dispatched by hitbox, so a listener on a five-point-wide
    /// divider stops firing the moment the pointer leaves it sideways — which
    /// is the first thing a horizontal drag does.
    pub(crate) fn apply_pane_divider_drag(
        &mut self,
        pointer_x: gpui_kit::Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.pane_split_drag else {
            return;
        };
        let content_width = window.viewport_size().width;
        // The divider travels with the pointer: its position at grab time plus
        // the pointer's travel since then.
        let divider_x = drag.start_x + (pointer_x - drag.pointer_x);
        self.pane_split_ratio = pane_split::split_ratio_for_pointer(
            divider_x,
            content_width,
            pane_split::DIVIDER_WIDTH,
        );
        cx.notify();
    }

    /// End an in-flight pane divider drag, if any.
    pub(crate) fn finish_pane_divider_drag(&mut self, cx: &mut Context<Self>) {
        if self.pane_split_drag.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn render_pane(
        &self,
        slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let slot_tag = slot.as_str();
        let slot_index: usize = match slot {
            PaneSlot::Left => 0,
            PaneSlot::Right => 1,
        };
        let pane_focused = self.pane_focus(slot).contains_focused(window, cx);
        let tab_state = self.active_tab(slot);
        let active_tab_id = tab_state.map(|tab| tab.id);
        let pane_side = tab_state.and_then(|tab| tab.fs_side());
        let is_empty_target = tab_state.is_none_or(|tab| matches!(tab.target, PaneTarget::Empty));
        let is_remote_refreshing = tab_state
            .and_then(|tab| tab.remote())
            .is_some_and(|remote| remote.pane.is_refreshing);
        let show_hidden_files = self.show_hidden_files(slot);
        // One full-listing scan per pane per frame: both the row count and the
        // filter-bar "N of M" total come from the same derived snapshot.
        let visible_counts = self.visible_counts(slot);
        let entry_count = visible_counts.with_query;
        let remote_error = tab_state
            .and_then(|tab| tab.remote())
            .and_then(|remote| remote.pane.error.clone());
        let local_error = tab_state
            .and_then(|tab| tab.local())
            .and_then(|local| local.error.clone());
        let is_local_loading = tab_state
            .and_then(|tab| tab.local())
            .is_some_and(|local| local.is_loading);
        let remote_browsing = tab_state
            .and_then(|tab| tab.remote())
            .is_some_and(|remote| matches!(remote.connection, ConnectionState::Connected { .. }));
        let show_file_chrome = match tab_state.map(|tab| &tab.target) {
            Some(PaneTarget::Local(_)) => true,
            Some(PaneTarget::Remote(_)) => remote_browsing,
            _ => false,
        };
        let pane_width = window.viewport_size().width
            * self.pane_split_weight(slot, window.viewport_size().width);
        let file_columns = FileListColumns::for_pane_width(pane_width);
        let compact_breadcrumb = pane_width < px(340.0);
        let inline_edit = self
            .modal_inputs
            .inline_edit
            .as_ref()
            .filter(|edit| edit.slot == slot)
            .cloned();

        let (path_label, sort) = match tab_state {
            Some(tab) => match &tab.target {
                PaneTarget::Empty => (None, tab.sort.clone()),
                PaneTarget::Local(local) => (
                    local.path.as_ref().map(|path| path.as_str().to_string()),
                    tab.sort.clone(),
                ),
                PaneTarget::Remote(remote) => (
                    remote
                        .pane
                        .path
                        .as_ref()
                        .map(|path| path.as_str().to_string()),
                    tab.sort.clone(),
                ),
            },
            None => (None, Default::default()),
        };

        let pane_placeholder_name = match pane_side {
            Some(FsSide::Local) => "My Mac",
            Some(FsSide::Remote) => "Server",
            None => "New Tab",
        };
        let list_container_id = format!("{slot_tag}-list-container");
        let can_navigate_back = self.pane_can_navigate_back(slot);
        let can_navigate_forward = self.pane_can_navigate_forward(slot);

        // Slot-aligned transfer button: Left points right (`→`), Right points
        // left (`←`), enabled only when the two active panes form a connected
        // `Local ↔ Remote` pair and this pane has a selection.
        let opposite_tab = self.active_tab(slot.opposite());
        let opposite_side = opposite_tab.and_then(|tab| tab.fs_side());
        let selected_count = tab_state
            .map(|tab| tab.selection.selected_paths.len())
            .unwrap_or(0);
        let transfer_icon = match slot {
            PaneSlot::Left => IconName::ChevronRight,
            PaneSlot::Right => IconName::ChevronLeft,
        };
        let (can_transfer, transfer_tooltip) = match (pane_side, opposite_side) {
            (Some(FsSide::Local), Some(FsSide::Remote)) => {
                let remote_connected =
                    opposite_tab.is_some_and(|tab| connected_transfer_session(tab).is_some());
                let tooltip = if remote_connected {
                    labeled_shortcut("Upload to Opposite Pane", "UploadSelection")
                } else {
                    "Connect to the server in the opposite pane to upload".to_string()
                };
                (remote_connected && selected_count > 0, tooltip)
            }
            (Some(FsSide::Remote), Some(FsSide::Local)) => {
                let remote_connected =
                    tab_state.is_some_and(|tab| connected_transfer_session(tab).is_some());
                let tooltip = if remote_connected {
                    labeled_shortcut("Download to Opposite Pane", "DownloadSelection")
                } else {
                    "Connect to the server to download".to_string()
                };
                (remote_connected && selected_count > 0, tooltip)
            }
            (Some(FsSide::Local), Some(FsSide::Local)) => {
                let tooltip = match slot {
                    PaneSlot::Left => "Copy to Right Pane",
                    PaneSlot::Right => "Copy to Left Pane",
                };
                (selected_count > 0, tooltip.to_string())
            }
            (Some(FsSide::Remote), Some(FsSide::Remote)) => {
                let both_connected = tab_state
                    .is_some_and(|tab| connected_transfer_session(tab).is_some())
                    && opposite_tab.is_some_and(|tab| connected_transfer_session(tab).is_some());
                let tooltip = if both_connected {
                    match slot {
                        PaneSlot::Left => "Transfer to Right Pane",
                        PaneSlot::Right => "Transfer to Left Pane",
                    }
                } else {
                    "Connect both servers to transfer"
                };
                (both_connected && selected_count > 0, tooltip.to_string())
            }
            _ => (
                false,
                "Open local folders or a server connection to transfer".to_string(),
            ),
        };

        let remote_disconnected_or_empty =
            tab_state
                .and_then(|tab| tab.remote())
                .is_some_and(|remote| {
                    matches!(
                        remote.connection,
                        ConnectionState::Empty
                            | ConnectionState::Disconnected { .. }
                            | ConnectionState::Failed { .. }
                    )
                });

        // Rule between the path bar's functional clusters. Both panes build the
        // same rules, so each selector names its slot.
        let bar_separator = |boundary: &'static str| {
            div()
                .flex_none()
                .w(px(1.0))
                .h(px(14.0))
                .bg(theme.colors.border)
                .debug_selector(move || format!("path-bar-separator-{slot_tag}-{boundary}"))
        };

        let path_bar = div()
            .flex()
            .flex_none()
            .min_w_0()
            .w_full()
            .overflow_x_hidden()
            .items_center()
            .gap(px(2.0))
            .h(theme.sizes.path_bar_height)
            .px(px(6.0))
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(if pane_focused {
                theme.colors.border_focused
            } else {
                theme.colors.border
            })
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-back")),
                    IconName::ChevronLeft,
                    labeled_shortcut("Back", "NavigateBack"),
                )
                .disabled(!can_navigate_back)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.navigate_focused(HistoryOp::Back, window, cx);
                })),
            )
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-forward")),
                    IconName::ChevronRight,
                    labeled_shortcut("Forward", "NavigateForward"),
                )
                .disabled(!can_navigate_forward)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.navigate_focused(HistoryOp::Forward, window, cx);
                })),
            )
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-up")),
                    IconName::ArrowUp,
                    labeled_shortcut("Up One Level", "ParentDirectory"),
                )
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.go_to_parent_directory(window, cx);
                })),
            )
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-refresh")),
                    IconName::Refresh,
                    labeled_shortcut("Refresh", "RefreshPane"),
                )
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.refresh_focused_pane(window, cx);
                })),
            )
            .child(bar_separator("navigation-breadcrumb"))
            .child({
                let text_color = if pane_focused {
                    theme.colors.text
                } else {
                    theme.colors.text_muted
                };
                let muted_color = theme.colors.text_muted;
                let hover_background = theme.colors.element_hover;
                let active_background = theme.colors.element_active;

                let mut trail = div()
                    .id(("path-breadcrumb", slot_index))
                    .debug_selector(move || format!("path-breadcrumb-{slot_tag}"))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h(px(24.0))
                    .items_center()
                    .gap_1()
                    .px_2()
                    .rounded(theme.sizes.input_radius)
                    .bg(theme.input_background(false))
                    .border_1()
                    .border_color(theme.colors.border)
                    .overflow_x_hidden();

                match (path_label.as_deref(), pane_side, active_tab_id) {
                    (Some(path), Some(side), Some(tab_id)) => {
                        let segments = breadcrumb_segments(path);
                        let display =
                            breadcrumb_display_indices(segments.len(), compact_breadcrumb);
                        let display_len = display.len();
                        // Root label is already "/"; omit the separator after it so we
                        // never render "//Users".
                        let mut skip_next_separator = false;
                        let mut first = true;
                        for (display_i, index_opt) in display.into_iter().enumerate() {
                            let is_last = display_i + 1 == display_len;
                            if !first && !skip_next_separator {
                                trail = trail.child(
                                    div()
                                        .flex_none()
                                        .text_role(&theme, theme.typography.secondary)
                                        .text_color(muted_color)
                                        .child("/"),
                                );
                            }
                            first = false;
                            skip_next_separator = false;

                            match index_opt {
                                None => {
                                    trail = trail.child(
                                        div()
                                            .flex_none()
                                            .text_role(&theme, theme.typography.secondary)
                                            .text_color(muted_color)
                                            .child("…"),
                                    );
                                }
                                Some(seg_i) => {
                                    let (label, absolute) = &segments[seg_i];
                                    let is_root = label == "/";
                                    if is_root {
                                        skip_next_separator = true;
                                    }
                                    let label = label.clone();
                                    let absolute = absolute.clone();
                                    let element_id =
                                        ("breadcrumb-seg", slot_index * 1000 + display_i);
                                    trail = trail.child(
                                        div()
                                            .id(element_id)
                                            // Per-slot selector so a test can assert
                                            // the trail stays inside a narrow pane.
                                            .debug_selector(move || {
                                                format!("breadcrumb-segment-{slot_tag}-{display_i}")
                                            })
                                            .when(is_last, |seg| {
                                                // Priority to the current directory:
                                                // shrinks much slower than parent segments (§12.1).
                                                seg.flex_shrink(1.0).min_w(px(72.0))
                                            })
                                            .when(!is_last, |seg| {
                                                seg.flex_shrink(3.0).min_w(px(16.0))
                                            })
                                            .truncate()
                                            .px_1()
                                            .py_0p5()
                                            .rounded(theme.sizes.button_radius)
                                            .text_role(
                                                &theme,
                                                if is_last {
                                                    theme.typography.body_medium
                                                } else {
                                                    theme.typography.secondary
                                                },
                                            )
                                            .text_color(if is_last {
                                                text_color
                                            } else {
                                                muted_color
                                            })
                                            .cursor_pointer()
                                            .hover(|style| {
                                                style.bg(hover_background).text_color(text_color)
                                            })
                                            .active(|style| style.bg(active_background))
                                            .tooltip(text_tooltip(absolute.clone()))
                                            .on_click(cx.listener(
                                                move |workspace, _event, window, cx| {
                                                    workspace.state.focused_slot = slot;
                                                    match side {
                                                        FsSide::Local => {
                                                            workspace.navigate_tab_local(
                                                                tab_id,
                                                                LocalPath::new(absolute.clone()),
                                                                HistoryOp::Push,
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                        FsSide::Remote => {
                                                            workspace.navigate_tab_remote(
                                                                tab_id,
                                                                RemotePath::new(absolute.clone()),
                                                                HistoryOp::Push,
                                                                cx,
                                                            );
                                                        }
                                                    }
                                                },
                                            ))
                                            .child(label),
                                    );
                                }
                            }
                        }
                    }
                    _ => {
                        trail = trail.child(
                            div()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(text_color)
                                .truncate()
                                .child(pane_placeholder_name.to_string()),
                        );
                    }
                }
                trail
            })
            .when(is_remote_refreshing && entry_count > 0, |bar| {
                bar.child(
                    div()
                        .flex_none()
                        .text_role(&theme, theme.typography.label)
                        .text_color(theme.colors.text_muted)
                        .child("Refreshing…"),
                )
            })
            .child(bar_separator("breadcrumb-file-actions"))
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-copy-path")),
                    IconName::Copy,
                    labeled_shortcut("Copy Path", "CopyPath"),
                )
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.copy_focused_path(cx);
                })),
            )
            .child({
                let hidden_tooltip = if show_hidden_files {
                    labeled_shortcut("Hide Hidden Files", "ToggleHiddenFiles")
                } else {
                    labeled_shortcut("Show Hidden Files", "ToggleHiddenFiles")
                };
                icon_button(
                    SharedString::from(format!("{slot_tag}-toggle-hidden")),
                    if show_hidden_files {
                        IconName::Eye
                    } else {
                        IconName::EyeOff
                    },
                    hidden_tooltip,
                )
                .emphasis(show_hidden_files)
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.toggle_hidden_files_for(slot, cx);
                }))
            })
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-new-folder")),
                    IconName::Plus,
                    labeled_shortcut("New Folder", "NewFolder"),
                )
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.begin_new_folder(window, cx);
                })),
            )
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-delete")),
                    IconName::Trash,
                    labeled_shortcut("Delete", "DeleteSelection"),
                )
                .disabled(is_empty_target)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.request_delete_selection(window, cx);
                })),
            )
            .child(bar_separator("file-actions-transfer"))
            .child(
                icon_button(
                    SharedString::from(format!("{slot_tag}-transfer")),
                    transfer_icon,
                    transfer_tooltip,
                )
                .emphasis(can_transfer)
                .disabled(!can_transfer)
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.transfer_selection_to_opposite_pane(slot, cx);
                })),
            );

        let target_host = tab_state.map(|tab| tab.title.clone()).unwrap_or_default();
        let connect_button = |id: String, label: &'static str| {
            text_button(SharedString::from(id.clone()), label).on_click(cx.listener(
                move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    workspace.request_connect(window, cx);
                },
            ))
        };
        let edit_connection_button = |id: String| {
            text_button(SharedString::from(id.clone()), "Edit Connection…").on_click(cx.listener(
                move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    if let Some(tab_id) = active_tab_id {
                        workspace.open_connect_form_for_tab(tab_id, window, cx);
                    } else {
                        workspace.open_connect_form(window, cx);
                    }
                },
            ))
        };
        let open_local_network_settings_button = |id: String| {
            text_button(SharedString::from(id), "Open Network Settings").on_click(cx.listener(
                |workspace, _event, _window, cx| {
                    workspace.open_local_network_settings(cx);
                },
            ))
        };
        let retry_directory_button = |id: String| {
            text_button(SharedString::from(id), "Try Again").on_click(cx.listener(
                move |workspace, _event, window, cx| {
                    workspace.state.focused_slot = slot;
                    let Some(tab) = workspace.active_tab(slot) else {
                        return;
                    };
                    let tab_id = tab.id;
                    if let Some(path) = tab.remote().and_then(|remote| remote.pane.path.clone()) {
                        workspace.request_remote_directory(tab_id, path, cx);
                    } else {
                        workspace.refresh_focused_pane(window, cx);
                    }
                },
            ))
        };

        let needs_launcher_recents = is_empty_target || remote_disconnected_or_empty;
        let recent_rows: Vec<(u64, SharedString, Option<SharedString>, SharedString)> =
            if needs_launcher_recents {
                cx.resources()
                    .recents
                    .entries()
                    .iter()
                    .take(6)
                    .map(|entry| {
                        let full = SharedString::from(format_recent_label(entry));
                        let endpoint = format!("{}@{}:{}", entry.username, entry.host, entry.port);
                        match entry
                            .display_name
                            .as_deref()
                            .filter(|name| !name.is_empty())
                        {
                            Some(name) => (
                                entry.id,
                                SharedString::from(name),
                                Some(SharedString::from(endpoint)),
                                full,
                            ),
                            None => (entry.id, SharedString::from(endpoint), None, full),
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let launcher_with_recents = |title: Option<SharedString>,
                                     detail: Option<SharedString>,
                                     actions: Vec<gpui_kit::AnyElement>,
                                     window: &mut Window,
                                     cx: &mut Context<Self>| {
            let theme = cx.theme();
            let rows = recent_rows.clone();
            let surface = div().flex().flex_col().items_center().py_3().px_3().child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(340.0))
                    .debug_selector(move || format!("pane-empty-card-{slot_tag}"))
                    .when(title.is_some() || detail.is_some(), |container| {
                        container.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_1()
                                .mb_4()
                                .when_some(title, |container, title| {
                                    container.child(
                                        div()
                                            .text_role(theme, theme.typography.title)
                                            .text_color(theme.colors.text)
                                            .child(title),
                                    )
                                })
                                .when_some(detail, |container, detail| {
                                    container.child(
                                        div()
                                            .text_role(theme, theme.typography.body)
                                            .text_color(theme.colors.text_muted)
                                            .text_center()
                                            .child(detail),
                                    )
                                }),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .children(actions),
                    ),
            );
            if rows.is_empty() {
                surface.flex_1().justify_center().into_any_element()
            } else {
                let row_count = rows.len();
                let recents = div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .w_full()
                    .px_3()
                    .pb_3()
                    .child(
                        div().flex().flex_col().w_full().max_w(px(340.0)).child(
                            div()
                                .flex()
                                .flex_col()
                                .w_full()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(theme.colors.border)
                                .bg(theme.colors.elevated_surface)
                                .overflow_hidden()
                                .children(rows.into_iter().enumerate().flat_map(
                                    |(index, (id, primary, endpoint, full))| {
                                        let divider = (index + 1 < row_count).then(|| {
                                            div()
                                                .mx(px(12.0))
                                                .h(px(1.0))
                                                .bg(theme.colors.border)
                                                .opacity(0.45)
                                                .into_any_element()
                                        });
                                        let row = div()
                                                .id(SharedString::from(format!(
                                                    "recent-{slot_tag}-{id}"
                                                )))
                                                .debug_selector(move || {
                                                    format!("recent-{slot_tag}-{id}")
                                                })
                                                .flex()
                                                .items_center()
                                                .gap(px(8.0))
                                                .h(px(32.0))
                                                .px(px(12.0))
                                                .cursor_pointer()
                                                .tooltip(text_tooltip(full))
                                                .hover(|style| {
                                                    style.bg(theme.colors.element_hover)
                                                })
                                                .active(|style| {
                                                    style.bg(theme.colors.element_active)
                                                })
                                                .child(icon(
                                                    IconName::Server,
                                                    theme.colors.text_muted,
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_role(theme, theme.typography.body)
                                                        .text_color(theme.colors.text)
                                                        .child(primary),
                                                )
                                                .when_some(endpoint, |row, endpoint| {
                                                    row.child(
                                                        div()
                                                            .flex_none()
                                                            .max_w(px(156.0))
                                                            .truncate()
                                                            .text_role(
                                                                theme,
                                                                theme.typography.secondary,
                                                            )
                                                            .text_color(theme.colors.text_muted)
                                                            .child(endpoint),
                                                    )
                                                })
                                                .on_click(cx.listener(
                                                    move |workspace, _event, window, cx| {
                                                        workspace.state.focused_slot = slot;
                                                        if let Some(tab_id) = active_tab_id {
                                                            workspace
                                                                .open_recent_connection_for_tab(
                                                                    tab_id, id, window, cx,
                                                                );
                                                        } else {
                                                            workspace.open_recent_connection(
                                                                id, window, cx,
                                                            );
                                                        }
                                                    },
                                                ))
                                                .on_mouse_up(
                                                    gpui_kit::MouseButton::Right,
                                                    cx.listener(
                                                        move |workspace,
                                                              event: &gpui_kit::MouseUpEvent,
                                                              window,
                                                              cx| {
                                                            cx.stop_propagation();
                                                            workspace.state.focused_slot = slot;
                                                            workspace.focus_pane(slot, window, cx);
                                                            workspace.show_recent_context_menu(
                                                                id,
                                                                event.position,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ),
                                                )
                                                .into_any_element();
                                        std::iter::once(row).chain(divider)
                                    },
                                )),
                        ),
                    );
                let pane_ui = self.pane_ui(slot);
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(surface.flex_none())
                    .child(
                        div().flex().justify_center().w_full().px_3().child(
                            div()
                                .w_full()
                                .max_w(px(340.0))
                                .px_1()
                                .pb_1p5()
                                .text_role(theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child("Recent Connections"),
                        ),
                    )
                    .child(macsftp_ui::scroll_area(
                        SharedString::from(format!("pane-empty-{slot_tag}")),
                        recents,
                        &pane_ui.empty_scroll,
                        &pane_ui.empty_scrollbar,
                        window,
                        cx,
                    ))
                    .into_any_element()
            }
        };

        let render_empty_launcher = |window: &mut Window, cx: &mut Context<Self>| {
            let theme = cx.theme().clone();
            let focus = window
                .use_keyed_state(
                    SharedString::from(format!("connect-remote-{slot_tag}")),
                    cx,
                    |_, cx| cx.focus_handle(),
                )
                .read(cx)
                .clone();
            let focused = focus.is_focused(window);
            let connect_action = gpui_kit::base::Button::new(SharedString::from(format!(
                "connect-remote-{slot_tag}"
            )))
            // app_actions.rs excludes this context from OpenSelectedEntry.
            .key_context("ConnectionEntry")
            .track_focus(&focus)
            .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                window.focus(&focus, cx);
                cx.stop_propagation();
            })
            .accessibility_label(match slot {
                PaneSlot::Left => "Connect to Server in Left Pane",
                PaneSlot::Right => "Connect to Server in Right Pane",
            })
            .debug_selector(move || format!("connect-remote-{slot_tag}"))
            .flex()
            .items_center()
            .justify_between()
            .w(px(160.0))
            .h(px(34.0))
            .px_3()
            .relative()
            .rounded(theme.sizes.button_radius)
            .border_1()
            .border_color(if focused {
                theme.colors.border_focused
            } else {
                theme.colors.accent
            })
            .cursor_pointer()
            .bg(theme.colors.accent)
            .text_role(&theme, theme.typography.body)
            .text_color(theme.colors.text_on_accent)
            .hover(|style| style.opacity(0.9))
            .active(|style| style.opacity(0.8))
            .when(focused, |button| {
                button.child(
                    div()
                        .absolute()
                        .top(-theme.sizes.button_focus_ring - px(1.0))
                        .left(-theme.sizes.button_focus_ring - px(1.0))
                        .right(-theme.sizes.button_focus_ring - px(1.0))
                        .bottom(-theme.sizes.button_focus_ring - px(1.0))
                        .border(theme.sizes.button_focus_ring)
                        .rounded(px(8.0))
                        .border_color(gpui_kit::Hsla {
                            a: 0.5,
                            ..theme.colors.border_focused
                        }),
                )
            })
            .child("Connect…")
            .child(
                div()
                    .opacity(0.6)
                    .text_role(&theme, theme.typography.shortcut)
                    .child("⌘⇧R"),
            )
            .on_click(cx.listener(move |workspace, _event, window, cx| {
                workspace.state.focused_slot = slot;
                if let Some(tab_id) = active_tab_id {
                    workspace.open_connect_form_for_tab(tab_id, window, cx);
                } else {
                    workspace.request_connect(window, cx);
                }
            }))
            .into_any_element();
            let tailscale_action = text_button(
                SharedString::from(format!("open-tailscale-{slot_tag}")),
                "Tailscale…",
            )
            .on_click(cx.listener(move |workspace, _event, window, cx| {
                workspace.state.focused_slot = slot;
                if let Some(tab_id) = active_tab_id {
                    workspace.open_connect_form_for_tab(tab_id, window, cx);
                } else {
                    workspace.request_connect(window, cx);
                }
                workspace.toggle_connect_tailscale_picker(window, cx);
            }))
            .into_any_element();
            let local_action = text_button(
                SharedString::from(format!("open-local-{slot_tag}")),
                "Local Files",
            )
            .on_click(cx.listener(move |workspace, _event, window, cx| {
                workspace.state.focused_slot = slot;
                if let Some(tab_id) = active_tab_id {
                    let path = workspace.default_local_path.clone();
                    workspace.switch_tab_to_local(tab_id, path, window, cx);
                }
            }))
            .into_any_element();
            let profiles_action = text_button(
                SharedString::from(format!("open-profiles-{slot_tag}")),
                "Servers…",
            )
            .on_click(cx.listener(move |workspace, _event, window, cx| {
                workspace.state.focused_slot = slot;
                if workspace.can_switch_surface(cx) {
                    workspace.modal_inputs.about_open = false;
                    workspace.surface = WorkspaceSurface::Settings;
                    workspace.set_settings_section(SettingsSection::Profiles, cx);
                    workspace.workspace_focus.focus(window, cx);
                    cx.notify();
                }
            }))
            .into_any_element();

            launcher_with_recents(
                None,
                None,
                vec![
                    connect_action,
                    tailscale_action,
                    local_action,
                    profiles_action,
                ],
                window,
                cx,
            )
        };

        let connection_placeholder: Option<gpui_kit::AnyElement> = match tab_state
            .map(|tab| &tab.target)
        {
            None | Some(PaneTarget::Empty) => Some(render_empty_launcher(window, cx)),
            Some(PaneTarget::Local(_)) => local_error.as_ref().map(|error| {
                empty_state(error.title.clone(), vec![])
                    .detail(error.message.clone())
                    .into_any_element()
            }),
            Some(PaneTarget::Remote(remote)) => match &remote.connection {
                ConnectionState::Empty => Some(render_empty_launcher(window, cx)),
                ConnectionState::Connecting { .. } | ConnectionState::Reconnecting { .. } => Some(
                    empty_state(
                        format!("Connecting to {target_host}…"),
                        vec![
                            text_button(
                                SharedString::from(format!("cancel-connect-{slot_tag}")),
                                "Cancel",
                            )
                            .on_click(cx.listener(
                                move |workspace, _event, window, cx| {
                                    workspace.state.focused_slot = slot;
                                    if let Some(tab_id) = active_tab_id {
                                        workspace.cancel_connect_for_tab(tab_id, window, cx);
                                    }
                                },
                            )),
                        ],
                    )
                    .into_any_element(),
                ),
                ConnectionState::AwaitingHostKey { .. } => Some(
                    empty_state(
                        format!("Verify Server Identity · {target_host}"),
                        vec![
                            text_button(
                                SharedString::from(format!("cancel-host-key-{slot_tag}")),
                                "Cancel",
                            )
                            .on_click(cx.listener(
                                move |workspace, _event, window, cx| {
                                    workspace.state.focused_slot = slot;
                                    if let Some(tab_id) = active_tab_id {
                                        workspace.cancel_connect_for_tab(tab_id, window, cx);
                                    }
                                },
                            )),
                        ],
                    )
                    .into_any_element(),
                ),
                ConnectionState::Disconnected {
                    reason: macsftp_core::DisconnectReason::Error(error),
                } if error.code == macsftp_core::ErrorCode::LocalNetworkPermissionDenied => Some({
                    let mut detail = error.message.clone();
                    if let Some(hint) = error.detail.as_deref().filter(|hint| !hint.is_empty()) {
                        detail.push(' ');
                        detail.push_str(hint);
                    }
                    empty_state(
                        error.title.clone(),
                        vec![
                            open_local_network_settings_button(format!(
                                "open-local-network-settings-{slot_tag}"
                            )),
                            connect_button(format!("retry-connect-remote-{slot_tag}"), "Try Again"),
                        ],
                    )
                    .detail(detail)
                    .into_any_element()
                }),
                ConnectionState::Disconnected {
                    reason: macsftp_core::DisconnectReason::Error(error),
                } => Some(launcher_with_recents(
                    Some(error.title.clone().into()),
                    Some(error.message.clone().into()),
                    vec![
                        connect_button(format!("reconnect-remote-{slot_tag}"), "Reconnect")
                            .into_any_element(),
                        edit_connection_button(format!("edit-connection-disconnected-{slot_tag}"))
                            .into_any_element(),
                    ],
                    window,
                    cx,
                )),
                ConnectionState::Disconnected { .. } => Some(launcher_with_recents(
                    Some("Disconnected".into()),
                    None,
                    vec![
                        connect_button(format!("reconnect-remote-{slot_tag}"), "Reconnect")
                            .into_any_element(),
                        edit_connection_button(format!("edit-connection-disconnected-{slot_tag}"))
                            .into_any_element(),
                    ],
                    window,
                    cx,
                )),
                ConnectionState::Failed { error } => Some({
                    let retry_id = format!("retry-connect-remote-{slot_tag}");
                    let edit_id = format!("edit-connection-failed-{slot_tag}");
                    let mut actions = Vec::new();
                    if error.retryable {
                        actions.push(
                            connect_button(retry_id.clone(), "Try Again")
                                .primary(true)
                                .debug_selector(retry_id),
                        );
                    }
                    actions.push(
                        edit_connection_button(edit_id.clone())
                            .primary(!error.retryable)
                            .debug_selector(edit_id),
                    );
                    let mut detail = error.message.clone();
                    if let Some(extra) = error.detail.as_deref().filter(|text| !text.is_empty()) {
                        if !detail.is_empty() {
                            detail.push('\n');
                        }
                        detail.push_str(extra);
                    }
                    empty_state(error.title.clone(), actions)
                        .detail(detail)
                        .into_any_element()
                }),
                ConnectionState::Connected { .. } => remote_error.as_ref().map(|error| {
                    empty_state(
                        error.title.clone(),
                        vec![retry_directory_button(format!(
                            "retry-remote-directory-{slot_tag}"
                        ))],
                    )
                    .detail(error.message.clone())
                    .into_any_element()
                }),
            },
        };

        let list: gpui_kit::AnyElement = if let Some(placeholder) = connection_placeholder {
            placeholder
        } else if entry_count == 0 && (is_remote_refreshing || is_local_loading) {
            loading_state("Loading files…", window, cx).into_any_element()
        } else if entry_count == 0 && !self.filter_query(slot).is_empty() {
            empty_state("No matching items", vec![]).into_any_element()
        } else if entry_count == 0 {
            empty_state("This folder is empty", vec![]).into_any_element()
        } else {
            let workspace = cx.entity();
            let row_id_prefix: &'static str = match slot {
                PaneSlot::Left => "left-file-row",
                PaneSlot::Right => "right-file-row",
            };
            let mut list = uniform_list(
                SharedString::from(list_container_id.clone()),
                entry_count,
                move |visible_range, _window, cx| {
                    let workspace_view = workspace.read(cx);
                    let Some(tab) = workspace_view.active_tab(slot) else {
                        return Vec::new();
                    };
                    let Some(source_side) = tab.fs_side() else {
                        return Vec::new();
                    };
                    let tab_id = tab.id;
                    let selected_paths = &tab.selection.selected_paths;
                    let selected_set: HashSet<&str> = selected_paths
                        .iter()
                        .map(|path| match path {
                            EntryPath::Local(local_path) => local_path.as_str(),
                            EntryPath::Remote(remote_path) => remote_path.as_str(),
                        })
                        .collect();
                    let show_hidden = workspace_view.show_hidden_files(slot);
                    let query = workspace_view.filter_query(slot);
                    let is_identity = query.is_empty() && show_hidden;
                    // Only derive the ~60 rows on screen. `real_indices[i]`
                    // maps to visible position `visible_range.start + i`.
                    let real_indices = if is_identity {
                        Vec::new()
                    } else {
                        workspace_view.visible_indices_window(slot, visible_range.clone())
                    };

                    let mut dirty_edit_paths: HashSet<&str> = HashSet::new();
                    let mut other_tab_edit_paths: HashSet<&str> = HashSet::new();
                    if let PaneTarget::Remote(remote) = &tab.target {
                        let edit_sessions = &cx.resources().edit_sessions;
                        if edit_sessions.sessions().next().is_some() {
                            let connection_key = remote.connection_key.as_deref();
                            let mut active_by_io: std::collections::HashMap<&str, TabId> =
                                std::collections::HashMap::new();
                            let mut active_by_remote: std::collections::HashMap<&str, TabId> =
                                std::collections::HashMap::new();
                            for session in edit_sessions.sessions() {
                                if session.tab_id == tab_id && session.local_modified {
                                    dirty_edit_paths.insert(session.remote_path.as_str());
                                    dirty_edit_paths.insert(session.io_path.as_str());
                                }
                                if connection_key.is_some_and(|key| &session.connection_key == key)
                                {
                                    active_by_io.insert(session.io_path.as_str(), session.tab_id);
                                    active_by_remote
                                        .insert(session.remote_path.as_str(), session.tab_id);
                                }
                            }
                            for (path, owner_tab_id) in active_by_remote {
                                if !active_by_io.contains_key(path)
                                    && owner_tab_id != tab_id
                                    && workspace_view.is_tab_alive_anywhere(owner_tab_id, cx)
                                {
                                    other_tab_edit_paths.insert(path);
                                }
                            }
                            for (path, owner_tab_id) in active_by_io {
                                if owner_tab_id != tab_id
                                    && workspace_view.is_tab_alive_anywhere(owner_tab_id, cx)
                                {
                                    other_tab_edit_paths.insert(path);
                                }
                            }
                        }
                    }

                    visible_range
                        .enumerate()
                        .filter_map(|(offset, visible_index)| {
                            let real_index = if is_identity {
                                visible_index
                            } else {
                                *real_indices.get(offset)?
                            };
                            let (model, drag_item, is_selected) = match &tab.target {
                                PaneTarget::Empty => return None,
                                PaneTarget::Local(local) => {
                                    let entry = local.entries.get(real_index)?;
                                    let is_selected = selected_set.contains(entry.path.as_str());
                                    (
                                        FileRowModel {
                                            name: entry.name.clone().into(),
                                            kind: entry.kind,
                                            is_hidden: entry.is_hidden
                                                || entry.name.starts_with('.'),
                                            selected: is_selected,
                                            size_label: format_size_label(entry.kind, entry.size),
                                            modified_label: if file_columns.compact_modified {
                                                format_timestamp_date(entry.modified_at)
                                            } else {
                                                format_timestamp(entry.modified_at)
                                            },
                                        },
                                        EntryPath::Local(entry.path.clone()),
                                        is_selected,
                                    )
                                }
                                PaneTarget::Remote(remote) => {
                                    let entry = remote.pane.entries.get(real_index)?;
                                    let is_selected = selected_set.contains(entry.path.as_str());
                                    let is_dirty = dirty_edit_paths.contains(entry.path.as_str());
                                    let is_editing_in_other_tab = !is_dirty
                                        && other_tab_edit_paths.contains(entry.path.as_str());
                                    let display_name = if is_dirty {
                                        format!("● {}", entry.name)
                                    } else if is_editing_in_other_tab {
                                        format!("○ {}", entry.name)
                                    } else {
                                        entry.name.clone()
                                    };
                                    (
                                        FileRowModel {
                                            name: display_name.into(),
                                            kind: entry.kind,
                                            is_hidden: entry.name.starts_with('.'),
                                            selected: is_selected,
                                            size_label: format_size_label(entry.kind, entry.size),
                                            modified_label: if file_columns.compact_modified {
                                                format_timestamp_date(entry.modified_at)
                                            } else {
                                                format_timestamp(entry.modified_at)
                                            },
                                        },
                                        EntryPath::Remote(entry.path.clone()),
                                        is_selected,
                                    )
                                }
                            };
                            let workspace = workspace.clone();
                            let menu_workspace = workspace.clone();
                            Some(
                                file_row((row_id_prefix, visible_index), model, file_columns, cx)
                                    .on_click(move |event, window, cx| {
                                        workspace.update(cx, |workspace, cx| {
                                            workspace.on_row_clicked(
                                                slot,
                                                visible_index,
                                                event,
                                                window,
                                                cx,
                                            );
                                        });
                                    })
                                    .on_mouse_up(
                                        gpui_kit::MouseButton::Right,
                                        move |event, window, cx| {
                                            // Consume the right click so the pane
                                            // handler cannot open a second, blank-area
                                            // menu for the same click.
                                            cx.stop_propagation();
                                            menu_workspace.update(cx, |workspace, cx| {
                                                workspace.show_file_context_menu(
                                                    slot,
                                                    Some(visible_index),
                                                    event.position,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    )
                                    .on_drag(
                                        DragPayload::new(
                                            tab_id,
                                            slot,
                                            source_side,
                                            drag_item,
                                            is_selected,
                                            selected_paths.len(),
                                        ),
                                        |value: &DragPayload, _position, _window, cx| {
                                            let label = if value.item_count > 1 {
                                                format!("{} items", value.item_count)
                                            } else {
                                                match &value.path {
                                                    EntryPath::Local(path) => {
                                                        std::path::Path::new(path.as_str())
                                                            .file_name()
                                                            .map(|name| {
                                                                name.to_string_lossy().to_string()
                                                            })
                                                    }
                                                    EntryPath::Remote(path) => {
                                                        std::path::Path::new(path.as_str())
                                                            .file_name()
                                                            .map(|name| {
                                                                name.to_string_lossy().to_string()
                                                            })
                                                    }
                                                }
                                                .unwrap_or_else(|| "file".to_string())
                                            };
                                            cx.new(|_| DragPreview {
                                                label: label.into(),
                                            })
                                        },
                                    )
                                    .into_any_element(),
                            )
                        })
                        .collect()
                },
            )
            .track_scroll(self.scroll_handle(slot))
            .h_full()
            .w_full()
            .px(px(4.0));
            list.style().scrollbar_width = Some(px(0.0).into());
            list.into_any_element()
        };

        let list_aria_label = match (slot, pane_side) {
            (PaneSlot::Left, Some(FsSide::Local)) => "Left local files",
            (PaneSlot::Left, Some(FsSide::Remote)) => "Left remote files",
            (PaneSlot::Left, None) => "Left empty pane",
            (PaneSlot::Right, Some(FsSide::Local)) => "Right local files",
            (PaneSlot::Right, Some(FsSide::Remote)) => "Right remote files",
            (PaneSlot::Right, None) => "Right empty pane",
        };
        let filter_target = match slot {
            PaneSlot::Left => TextInputTarget::LeftFilter,
            PaneSlot::Right => TextInputTarget::RightFilter,
        };
        let viewport_selector = format!("{list_container_id}-viewport");
        let accepts_external_drop = self.pane_accepts_external_drop(slot, cx);
        let external_drop_background = theme.colors.element_selected;

        // The panes share the content area by flex weight, so the divider's
        // ratio decides how much each slot gets (see `pane_split`).
        div()
            .flex()
            .flex_col()
            .flex_grow(self.pane_split_weight(slot, window.viewport_size().width))
            .flex_shrink_1()
            .flex_basis(gpui_kit::relative(0.0))
            .min_w_0()
            .key_context("FilePane")
            .track_focus(self.pane_focus(slot))
            .on_key_down(cx.listener(move |workspace, event, window, cx| {
                if workspace
                    .modal_inputs
                    .inline_edit
                    .as_ref()
                    .is_some_and(|edit| edit.slot == slot)
                {
                    workspace.handle_inline_edit_key(event, window, cx);
                    return;
                }
                if workspace.pane_focus(slot).is_focused(window) {
                    workspace.handle_type_select_key(slot, event, window, cx);
                }
            }))
            .id(SharedString::from(format!("{slot_tag}-file-pane")))
            .debug_selector(move || format!("{slot_tag}-file-pane"))
            .on_mouse_up(
                gpui_kit::MouseButton::Right,
                cx.listener(
                    move |workspace, event: &gpui_kit::MouseUpEvent, window, cx| {
                        // Rows consume their own right clicks; anything that
                        // reaches the pane is a blank-area menu.
                        workspace.show_file_context_menu(slot, None, event.position, window, cx);
                    },
                ),
            )
            .drag_over::<gpui_kit::ExternalPaths>(move |style, _payload, _window, _cx| {
                if accepts_external_drop {
                    style.bg(external_drop_background)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(
                move |workspace, payload: &gpui_kit::ExternalPaths, _window, cx| {
                    workspace.begin_external_drop(slot, payload.paths(), cx);
                },
            ))
            .on_drop(cx.listener(move |workspace, payload: &DragPayload, _window, cx| {
                if payload.source_slot == slot {
                    return;
                }
                let Some(source_tab) = workspace.state.find_tab(payload.source_tab_id) else {
                    return;
                };
                if source_tab.fs_side() != Some(payload.source_side) {
                    return;
                }
                let Some(target_tab) = workspace.active_tab(slot) else {
                    return;
                };
                let source_tab_id = source_tab.id;
                let target_tab_id = target_tab.id;
                let selection = &source_tab.selection.selected_paths;
                match (source_tab.fs_side(), target_tab.fs_side()) {
                    (Some(FsSide::Local), Some(FsSide::Remote)) => {
                        let sources = payload.local_sources(selection);
                        if !sources.is_empty() {
                            workspace.begin_upload_between(
                                source_tab_id,
                                target_tab_id,
                                sources,
                                cx,
                            );
                        }
                    }
                    (Some(FsSide::Remote), Some(FsSide::Local)) => {
                        let sources = payload.remote_sources(selection);
                        if !sources.is_empty() {
                            workspace.begin_download_between(
                                source_tab_id,
                                target_tab_id,
                                sources,
                                cx,
                            );
                        }
                    }
                    (Some(FsSide::Local), Some(FsSide::Local)) => {
                        let sources = payload.local_sources(selection);
                        if !sources.is_empty() {
                            workspace.begin_local_copy_between(
                                source_tab_id,
                                target_tab_id,
                                sources,
                                cx,
                            );
                        }
                    }
                    (Some(FsSide::Remote), Some(FsSide::Remote)) => {
                        let sources = payload.remote_sources(selection);
                        if !sources.is_empty() {
                            workspace.begin_remote_transfer_between(
                                source_tab_id,
                                target_tab_id,
                                sources,
                                cx,
                            );
                        }
                    }
                    _ => {
                        workspace.show_status(
                            "Open local folders or a server connection in the two panes to transfer files."
                                .into(),
                            cx,
                        );
                    }
                }
            }))
            .child(self.render_pane_tab_bar(slot, cx))
            .when(show_file_chrome, |pane| {
                pane.child(path_bar).child(file_table_header(slot_tag, &sort, file_columns, cx, {
                    let entity = cx.entity();
                    move |field, _window, cx| {
                        entity.update(cx, |workspace, cx| {
                            workspace.apply_sort_field_for(slot, field, cx);
                        });
                    }
                }))
            })
            .when(show_file_chrome && self.pane_filter(slot).is_active(), |pane| {
                let filter = self.pane_filter(slot);
                let matched = entry_count;
                let total_after_hidden = visible_counts.after_hidden;
                let explicit_focus = filter.explicit_focus;
                let query_display = filter.query.clone();
                let filter_field_id = match slot {
                    PaneSlot::Left => "left-filter-input",
                    PaneSlot::Right => "right-filter-input",
                };
                let clear_id = SharedString::from(format!("{slot_tag}-filter-clear"));
                pane.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .border_b_1()
                        .border_color(theme.colors.border_focused)
                        .bg(theme.colors.surface)
                        .child(
                            div()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child("Filter Files:"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .when(explicit_focus, |row| {
                                    row.child(self.render_text_input(
                                        filter_target,
                                        filter_field_id,
                                        cx,
                                    ))
                                })
                                .when(!explicit_focus, |row| {
                                    row.child(
                                        div()
                                            .text_role(&theme, theme.typography.mono)
                                            .text_color(theme.colors.text)
                                            .truncate()
                                            .child(query_display),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child(format!("· {matched}/{total_after_hidden}")),
                        )
                        .child(
                            icon_button(clear_id, IconName::Close, "Clear Filter (Esc)").on_click(
                                cx.listener(move |workspace, _event, window, cx| {
                                    workspace.clear_filter(slot);
                                    workspace.focus_pane(slot, window, cx);
                                    cx.notify();
                                }),
                            ),
                        ),
                )
            })
            .when_some(inline_edit, |pane, edit| {
                let label = match &edit.kind {
                    crate::workspace::file_ops::InlineEditKind::Rename { .. } => "Rename",
                    crate::workspace::file_ops::InlineEditKind::NewFolder { .. } => "New Folder",
                };
                let inline_input_id = match slot {
                    PaneSlot::Left => "left-inline-edit",
                    PaneSlot::Right => "right-inline-edit",
                };
                let mut banner = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.colors.border_focused)
                    .bg(theme.colors.surface)
                    .child(
                        div()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(self.render_text_input(
                        TextInputTarget::InlineEdit,
                        inline_input_id,
                        cx,
                    )))
                    .child(
                        text_button(
                            SharedString::from(format!("{slot_tag}-inline-ok")),
                            "Confirm",
                        )
                        .on_click(cx.listener(|workspace, _event, window, cx| {
                            workspace.submit_inline_edit(window, cx);
                        })),
                    )
                    .child(
                        text_button(
                            SharedString::from(format!("{slot_tag}-inline-cancel")),
                            "Cancel",
                        )
                        .on_click(cx.listener(|workspace, _event, _window, cx| {
                            workspace.cancel_inline_edit(cx);
                        })),
                    );
                if let Some(error) = &edit.error {
                    banner = banner.child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.error)
                            .child(error.clone()),
                    );
                }
                pane.child(banner)
            })
            .child(
                div()
                    .id(SharedString::from(format!("{slot_tag}-file-list")))
                    .role(Role::List)
                    .aria_label(list_aria_label)
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .debug_selector(move || viewport_selector.clone())
                    .child(list)
                    .child(macsftp_ui::Scrollbar::vertical_uniform(
                        SharedString::from(format!("{slot_tag}-file-scrollbar")),
                        self.scroll_handle(slot),
                        self.pane_scrollbar(slot),
                        window,
                        cx,
                    )),
            )
    }

    pub(crate) fn render_about(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample("about", self.modal_inputs.about_open, window, cx);
        if !self.modal_inputs.about_open {
            return None;
        }
        let theme = cx.theme().clone();

        let mark = div()
            .size(px(72.0))
            .rounded(px(16.0))
            .bg(theme.colors.surface)
            .border_1()
            .border_color(theme.colors.border)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_role(&theme, theme.typography.display)
                    .text_color(theme.colors.accent)
                    .child("⇄"),
            );

        Some(
            div()
                .id("about-scrim")
                .key_context("About")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p(px(16.0))
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .track_focus(&self.modal_focus)
                .child(
                    div()
                        .w_full()
                        .max_w(px(380.0))
                        .p(px(24.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(16.0))
                        .rounded(theme.sizes.modal_radius)
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .shadow(theme.shadow_modal())
                        .child(mark)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_role(&theme, theme.typography.brand)
                                        .child("macSFTP"),
                                )
                                .child(
                                    div()
                                        .text_role(&theme, theme.typography.secondary)
                                        .text_color(theme.colors.text_muted)
                                        .child(format!("Version {}", env!("CARGO_PKG_VERSION"))),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .pt(px(8.0))
                                .child(
                                    text_button("about-copy-version", "Copy Version Info")
                                        .on_click(cx.listener(|workspace, _event, _window, cx| {
                                            workspace.copy_version_info(cx);
                                        })),
                                )
                                .child(text_button("about-close", "Close").primary(true).on_click(
                                    cx.listener(|workspace, _event, window, cx| {
                                        workspace.close_about(window, cx);
                                    }),
                                )),
                        ),
                )
                .into_any_element(),
        )
    }
}
