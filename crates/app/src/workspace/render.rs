use crate::workspace::TextInputTarget;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    AppContext, Context, IntoElement, ParentElement, Role, SharedString, Styled, Window,
    WindowControlArea, div, prelude::*, px, uniform_list,
};
use macsftp_core::{ConnectionState, EntryPath, LocalPath, RemotePath};
use macsftp_ui::{
    ActiveTheme, DragPreview, FileRowModel, IconName, TextRoleExt, connection_status, empty_state,
    file_row, file_table_header, format_size_label, format_timestamp, icon, icon_button,
    loading_state, tab, text_button, text_tooltip,
};
use std::collections::HashSet;

use crate::palette_commands::labeled_shortcut;
use crate::resources::ActiveResources;
use crate::workspace::overlay::OverlayFade;
use crate::workspace::{PaneSide, pane_split, view_state};

/// Left inset of the transparent titlebar reserved for the native macOS
/// traffic lights (`TitlebarOptions::traffic_light_position`).
pub(crate) const TRAFFIC_LIGHT_RESERVE: f32 = 80.0;
use crate::workspace::helpers::*;
use crate::workspace::nav::{breadcrumb_display_indices, breadcrumb_segments};
use macsftp_core::HistoryOp;

/// Payload for a row drag inside a file pane.
///
/// A drag carries the whole pane selection, not just the row under the pointer:
/// dragging one file out of a multi-selection is supposed to move all of them,
/// and the opposite pane already accepts several sources. `path` is the row the
/// gesture started on, kept so a single-row drag can name itself in the drag
/// preview.
#[derive(Clone, Debug)]
pub(crate) struct DragPayload {
    pub(crate) path: EntryPath,
    pub(crate) paths: Vec<EntryPath>,
}

impl DragPayload {
    /// Build the payload for dragging `path` out of `side`.
    ///
    /// The selection expands only when the grabbed row is part of it. Dragging
    /// an unselected row while something else is selected moves just that row,
    /// which is what a user aiming at one file expects.
    pub(crate) fn new(path: EntryPath, side: PaneSide, selection: &[EntryPath]) -> Self {
        let paths = if selection.contains(&path) && !selection.is_empty() {
            selection
                .iter()
                .filter(|candidate| {
                    matches!(
                        (side, candidate),
                        (PaneSide::Local, EntryPath::Local(_))
                            | (PaneSide::Remote, EntryPath::Remote(_))
                    )
                })
                .cloned()
                .collect()
        } else {
            vec![path.clone()]
        };
        Self { path, paths }
    }

    /// The local paths a drop on the remote pane uploads.
    pub(crate) fn local_sources(&self) -> Vec<LocalPath> {
        self.paths
            .iter()
            .filter_map(|path| match path {
                EntryPath::Local(local) => Some(local.clone()),
                EntryPath::Remote(_) => None,
            })
            .collect()
    }

    /// The remote paths a drop on the local pane downloads.
    pub(crate) fn remote_sources(&self) -> Vec<RemotePath> {
        self.paths
            .iter()
            .filter_map(|path| match path {
                EntryPath::Remote(remote) => Some(remote.clone()),
                EntryPath::Local(_) => None,
            })
            .collect()
    }
}

impl crate::workspace::Workspace {
    /// Native window title (§12.7): the active tab's title — the connection's
    /// name or host — or the app name while no tab is open. macOS shows it in
    /// Mission Control and the Window menu; the transparent titlebar keeps it
    /// out of the window itself.
    pub(crate) fn window_title(&self) -> String {
        self.active_tab()
            .map(|tab| tab.title.clone())
            .unwrap_or_else(|| crate::APP_NAME.to_string())
    }

    /// Push [`Self::window_title`] to the platform when it changed. Comparing
    /// against the platform title keeps unrelated renders free of AppKit work.
    pub(crate) fn sync_window_title(&self, window: &mut Window) {
        let title = self.window_title();
        if window.window_title() != title {
            window.set_window_title(&title);
        }
    }

    pub(crate) fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let active_tab_id = self.state.tabs.active_tab_id();

        let tabs = self.state.tabs.tabs().iter().map(|tab_state| {
            let tab_id = tab_state.id;
            let (status_color, status_label) = connection_status(&tab_state.connection, &theme);
            tab(
                ("tab", tab_id.0),
                tab_state.title.clone(),
                status_color,
                status_label,
                // The hover group is derived from the tab id so the close button
                // appears only while the pointer is on this tab.
                format!("tab-{}", tab_id.0),
            )
            .active(active_tab_id == Some(tab_id))
            .on_activate(cx.listener(move |workspace, _event, window, cx| {
                workspace.activate_tab(tab_id, window, cx);
            }))
            .on_close(cx.listener(move |workspace, _event, window, cx| {
                workspace.close_tab_by_id(tab_id, window, cx);
            }))
        });

        div()
            .flex()
            .flex_none()
            .items_center()
            .h(theme.sizes.tab_bar_height)
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(theme.colors.border)
            // Transparent-titlebar mode: the whole strip drags the window;
            // tabs/buttons paint above this hitbox and keep their clicks.
            .window_control_area(WindowControlArea::Drag)
            .child(div().w(px(TRAFFIC_LIGHT_RESERVE)).flex_none().h_full())
            .child(
                div()
                    .id("tab-strip")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .overflow_x_scroll()
                    .children(tabs),
            )
            .child(
                div().px_1().flex_none().flex().items_center().child(
                    icon_button(
                        "new-tab",
                        IconName::Plus,
                        labeled_shortcut("New Connection", "NewTab"),
                    )
                    .on_click(cx.listener(|workspace, _event, window, cx| {
                        workspace.open_new_tab(window, cx);
                    })),
                ),
            )
            // The window's top edge catches the light (§12.5). The hairline
            // paints over the first pixel row and is taken out of the flex
            // flow, so the frozen tab and button heights keep their geometry.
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

    /// Elevated MRU list for ctrl-tab. Confirm with Enter; Esc cancels (no key-up required).
    pub(crate) fn render_tab_switcher(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample("tab-switcher", self.tab_switcher.open, window, cx);
        let recent_tabs = self.state.tabs.recent_tabs();
        if !self.tab_switcher.open || recent_tabs.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let selected = self.tab_switcher.index.min(recent_tabs.len() - 1);

        let rows = recent_tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab_id)| {
                let tab_state = self.state.tabs.find_tab(*tab_id)?;
                let (status_color, status_label) = connection_status(&tab_state.connection, &theme);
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
                        .gap_2()
                        .px_2p5()
                        .py_1p5()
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
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .child(
                    div()
                        .key_context("TabSwitcher")
                        .track_focus(&self.modal_focus)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .w(px(360.0))
                        .max_h(px(360.0))
                        .p_3()
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .rounded(theme.sizes.modal_radius)
                        .shadow(theme.shadow_popover())
                        .child(
                            div()
                                .pb_2()
                                .border_b_1()
                                .border_color(theme.colors.border)
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child("Switch Tabs · Enter to select · Esc to cancel"),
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
        side: PaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let pane_focused = self.pane_focus(side).contains_focused(window, cx);
        let tab_state = self.active_tab();
        let is_remote_refreshing =
            side == PaneSide::Remote && tab_state.is_some_and(|tab| tab.remote.is_refreshing);
        let show_hidden_files = self.show_hidden_files(side, cx);
        let entry_count = self.entry_count(side, cx);
        let remote_error = (side == PaneSide::Remote)
            .then(|| tab_state.and_then(|tab| tab.remote.error.clone()))
            .flatten();
        let local_error = (side == PaneSide::Local)
            .then(|| tab_state.and_then(|tab| tab.local.error.clone()))
            .flatten();
        let inline_edit_active = self
            .modal_inputs
            .inline_edit
            .as_ref()
            .is_some_and(|edit| edit.side == side);

        let (path_label, sort) = match (tab_state, side) {
            (Some(tab), PaneSide::Local) => (
                tab.local
                    .path
                    .as_ref()
                    .map(|path| path.as_str().to_string()),
                tab.sort.clone(),
            ),
            (Some(tab), PaneSide::Remote) => (
                tab.remote
                    .path
                    .as_ref()
                    .map(|path| path.as_str().to_string()),
                tab.sort.clone(),
            ),
            (None, _) => (None, Default::default()),
        };

        let (pane_name, back_id, forward_id, up_id, refresh_id, copy_id, list_container_id) =
            match side {
                PaneSide::Local => (
                    "My Mac",
                    "local-back",
                    "local-forward",
                    "local-up",
                    "local-refresh",
                    "local-copy-path",
                    "local-list-container",
                ),
                PaneSide::Remote => (
                    "Server",
                    "remote-back",
                    "remote-forward",
                    "remote-up",
                    "remote-refresh",
                    "remote-copy-path",
                    "remote-list-container",
                ),
            };
        let can_navigate_back = self.pane_can_navigate_back(side);
        let can_navigate_forward = self.pane_can_navigate_forward(side);

        // Transfer affordances: enabled only when the tab is connected and
        // the relevant pane has a selection. This surfaces the previously
        // menu-only Upload/Download actions as visible, discoverable buttons.
        let connected = tab_state
            .is_some_and(|tab| matches!(tab.connection, ConnectionState::Connected { .. }));
        let local_selected = tab_state
            .map(|tab| {
                tab.selection
                    .selected_paths
                    .iter()
                    .filter(|path| matches!(path, EntryPath::Local(_)))
                    .count()
            })
            .unwrap_or(0);
        let remote_selected = tab_state
            .map(|tab| {
                tab.selection
                    .selected_paths
                    .iter()
                    .filter(|path| matches!(path, EntryPath::Remote(_)))
                    .count()
            })
            .unwrap_or(0);
        let can_upload = connected && local_selected > 0;
        let can_download = connected && remote_selected > 0;

        // Rule between the path bar's functional clusters. The icon buttons keep
        // their frozen 26x22 hit areas, so grouping is carried by the rule and
        // the existing spacing rather than by resizing anything. The rule takes
        // one pixel plus one gap, so the breadcrumb keeps its width. Both panes
        // build the same rules, so each selector names its side.
        let pane_tag = match side {
            PaneSide::Local => "local",
            PaneSide::Remote => "remote",
        };
        let bar_separator = |boundary: &'static str| {
            div()
                .flex_none()
                .w(px(1.0))
                .h(px(14.0))
                .bg(theme.colors.border)
                .debug_selector(move || format!("path-bar-separator-{pane_tag}-{boundary}"))
        };

        let path_bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(theme.sizes.path_bar_height)
            .px_2()
            .bg(theme.colors.surface)
            .border_b_1()
            .border_color(if pane_focused {
                theme.colors.border_focused
            } else {
                theme.colors.border
            })
            .child(
                icon_button(
                    back_id,
                    IconName::ChevronLeft,
                    labeled_shortcut("Back", "NavigateBack"),
                )
                .disabled(!can_navigate_back)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
                    workspace.navigate_focused(HistoryOp::Back, window, cx);
                })),
            )
            .child(
                icon_button(
                    forward_id,
                    IconName::ChevronRight,
                    labeled_shortcut("Forward", "NavigateForward"),
                )
                .disabled(!can_navigate_forward)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
                    workspace.navigate_focused(HistoryOp::Forward, window, cx);
                })),
            )
            .child(
                icon_button(
                    up_id,
                    IconName::ArrowUp,
                    labeled_shortcut("Up One Level", "ParentDirectory"),
                )
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
                    workspace.go_to_parent_directory(window, cx);
                })),
            )
            .child(
                icon_button(
                    refresh_id,
                    IconName::Refresh,
                    labeled_shortcut("Refresh", "RefreshPane"),
                )
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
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
                let side_tag: u32 = match side {
                    PaneSide::Local => 0,
                    PaneSide::Remote => 1,
                };

                let mut trail = div()
                    .id(("path-breadcrumb", side_tag as usize))
                    .debug_selector(move || format!("path-breadcrumb-{pane_tag}"))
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

                match path_label.as_deref() {
                    None => {
                        trail = trail.child(
                            div()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(text_color)
                                .truncate()
                                .child(pane_name.to_string()),
                        );
                    }
                    Some(path) => {
                        let segments = breadcrumb_segments(path);
                        let display = breadcrumb_display_indices(segments.len());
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
                                        ("breadcrumb-seg", side_tag as usize * 1000 + display_i);
                                    trail = trail.child(
                                        div()
                                            .id(element_id)
                                            // Per-pane selector so a test can assert
                                            // the trail stays inside a narrow pane.
                                            .debug_selector(move || {
                                                format!("breadcrumb-segment-{pane_tag}-{display_i}")
                                            })
                                            .when(is_last, |seg| {
                                                // Priority to the current directory:
                                                // shrinks much slower than parent segments (§12.1).
                                                seg.flex_shrink(1.0).min_w(px(32.0))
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
                                                    workspace.focused_side = side;
                                                    match side {
                                                        PaneSide::Local => {
                                                            workspace.navigate_pane_local(
                                                                LocalPath::new(absolute.clone()),
                                                                HistoryOp::Push,
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                        PaneSide::Remote => {
                                                            workspace.navigate_pane_remote(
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
                    copy_id,
                    IconName::Copy,
                    labeled_shortcut("Copy Path", "CopyPath"),
                )
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.focused_side = side;
                    workspace.copy_focused_path(cx);
                })),
            )
            .child({
                // Labels and icon differ by toggle state; chord always from registry.
                let hidden_tooltip = if show_hidden_files {
                    labeled_shortcut("Hide Hidden Files", "ToggleHiddenFiles")
                } else {
                    labeled_shortcut("Show Hidden Files", "ToggleHiddenFiles")
                };
                icon_button(
                    if side == PaneSide::Local {
                        "local-toggle-hidden"
                    } else {
                        "remote-toggle-hidden"
                    },
                    if show_hidden_files {
                        IconName::Eye
                    } else {
                        IconName::EyeOff
                    },
                    hidden_tooltip,
                )
                .emphasis(show_hidden_files)
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.focused_side = side;
                    workspace.toggle_hidden_files_for(side, cx);
                }))
            })
            .child(
                icon_button(
                    if side == PaneSide::Local {
                        "local-new-folder"
                    } else {
                        "remote-new-folder"
                    },
                    IconName::Plus,
                    labeled_shortcut("New Folder", "NewFolder"),
                )
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
                    workspace.begin_new_folder(window, cx);
                })),
            )
            .child(
                icon_button(
                    if side == PaneSide::Local {
                        "local-delete"
                    } else {
                        "remote-delete"
                    },
                    IconName::Trash,
                    labeled_shortcut("Delete", "DeleteSelection"),
                )
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focused_side = side;
                    workspace.request_delete_selection(window, cx);
                })),
            )
            .child(bar_separator("file-actions-transfer"))
            .when(side == PaneSide::Local, |bar| {
                bar.child(
                    icon_button(
                        "local-upload",
                        IconName::Upload,
                        labeled_shortcut("Upload", "UploadSelection"),
                    )
                    .emphasis(can_upload)
                    .disabled(!can_upload)
                    .on_click(cx.listener(
                        move |workspace, _event, _window, cx| {
                            workspace.focused_side = PaneSide::Local;
                            workspace.upload_selection(cx);
                        },
                    )),
                )
            })
            .when(side == PaneSide::Remote, |bar| {
                bar.child(
                    icon_button(
                        "remote-download",
                        IconName::Download,
                        labeled_shortcut("Download", "DownloadSelection"),
                    )
                    .emphasis(can_download)
                    .disabled(!can_download)
                    .on_click(cx.listener(
                        move |workspace, _event, _window, cx| {
                            workspace.focused_side = PaneSide::Remote;
                            workspace.download_selection(cx);
                        },
                    )),
                )
            });

        // Remote pane visualizes the connection lifecycle; the local
        // pane is always browsable. States per architecture §12.6.
        let target_host = tab_state.map(|tab| tab.title.clone()).unwrap_or_default();
        let connect_button = |id: &'static str, label: &'static str| {
            text_button(id, label).on_click(cx.listener(|workspace, _event, window, cx| {
                workspace.request_connect(window, cx);
            }))
        };
        let edit_connection_button = |id: &'static str| {
            text_button(id, "Edit Connection…").on_click(cx.listener(
                |workspace, _event, window, cx| {
                    workspace.open_connect_form(window, cx);
                },
            ))
        };
        let open_local_network_settings_button = |id: &'static str| {
            text_button(id, "Open Network Settings").on_click(cx.listener(
                |workspace, _event, _window, cx| {
                    workspace.open_local_network_settings(cx);
                },
            ))
        };
        let retry_directory_button = |id: &'static str| {
            text_button(id, "Try Again").on_click(cx.listener(|workspace, _event, window, cx| {
                let Some(tab) = workspace.active_tab() else {
                    return;
                };
                let tab_id = tab.id;
                if let Some(path) = tab.remote.path.clone() {
                    workspace.request_remote_directory(tab_id, path, cx);
                } else {
                    workspace.focused_side = PaneSide::Remote;
                    workspace.refresh_focused_pane(window, cx);
                }
            }))
        };

        let recent_rows: Vec<(u64, SharedString, Option<SharedString>, SharedString)> =
            if side == PaneSide::Remote {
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
        // Center the first connection action; recent connections retain their
        // top-aligned browsing layout.
        let remote_empty_with_recents =
            |title: Option<SharedString>,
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
                        .max_w(px(320.0))
                        .debug_selector(|| "remote-empty-card".into())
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
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .children(actions),
                        )
                        .when(!rows.is_empty(), |container| {
                            let row_count = rows.len();
                            container.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .w_full()
                                    .mt_6()
                                    .child(
                                        div()
                                            .px_1()
                                            .text_role(theme, theme.typography.label)
                                            .text_color(theme.colors.text_muted)
                                            .child("Recent Connections"),
                                    )
                                    .child(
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
                                                            .mx_2p5()
                                                            .h(px(1.0))
                                                            .bg(theme.colors.border)
                                                            .opacity(0.45)
                                                            .into_any_element()
                                                    });
                                                    let row = div()
                                                        .id(SharedString::from(format!(
                                                            "recent-{id}"
                                                        )))
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .h(px(30.0))
                                                        .px_2p5()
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
                                                                .text_role(
                                                                    theme,
                                                                    theme.typography.body,
                                                                )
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
                                                                    .text_color(
                                                                        theme.colors.text_muted,
                                                                    )
                                                                    .child(endpoint),
                                                            )
                                                        })
                                                        .on_click(cx.listener(
                                                            move |workspace, _event, window, cx| {
                                                                workspace.open_recent_connection(
                                                                    id, window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .on_mouse_up(
                                                            gpui_kit::MouseButton::Right,
                                                            cx.listener(
                                                                move |workspace,
                                                                      event: &gpui_kit::MouseUpEvent,
                                                                      window,
                                                                      cx| {
                                                                    workspace
                                                                        .show_recent_context_menu(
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
                            )
                        }),
                );
                if recent_rows.is_empty() {
                    surface.flex_1().justify_center().into_any_element()
                } else {
                    // The scroll content takes at least the viewport height so
                    // the card centers while it fits, and grows instead of
                    // overflowing negatively once the rows are taller than the
                    // pane (a negative offset would hide the top row from
                    // scrolling entirely).
                    macsftp_ui::scroll_area(
                        "remote-connection-empty",
                        div()
                            .flex()
                            .flex_col()
                            .justify_center()
                            .min_h_full()
                            .child(surface.flex_none()),
                        &self.remote_empty_scroll,
                        &self.remote_empty_scrollbar,
                        window,
                        cx,
                    )
                    .into_any_element()
                }
            };
        let connection_placeholder: Option<gpui_kit::AnyElement> = if side == PaneSide::Remote {
            match tab_state.map(|tab| &tab.connection) {
                Some(ConnectionState::Empty) => {
                    let theme = cx.theme().clone();
                    let focus = window
                        .use_keyed_state("connect-remote", cx, |_, cx| cx.focus_handle())
                        .read(cx)
                        .clone();
                    let focused = focus.is_focused(window);
                    let connect_action = gpui_kit::base::Button::new("connect-remote")
                        // app_actions.rs excludes this context from OpenSelectedEntry.
                        .key_context("ConnectionEntry")
                        .track_focus(&focus)
                        .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                            window.focus(&focus, cx);
                            cx.stop_propagation();
                        })
                        .accessibility_label("Connect to Server")
                        .debug_selector(|| "connect-remote".into())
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
                        .on_click(cx.listener(|workspace, _event, window, cx| {
                            workspace.request_connect(window, cx);
                        }))
                        .into_any_element();
                    Some(remote_empty_with_recents(
                        None,
                        None,
                        vec![connect_action],
                        window,
                        cx,
                    ))
                }
                Some(ConnectionState::Connecting { .. } | ConnectionState::Reconnecting { .. }) => {
                    Some(
                        empty_state(
                            format!("Connecting to {target_host}…"),
                            vec![
                                text_button("cancel-connect", "Cancel").on_click(cx.listener(
                                    |workspace, _event, window, cx| {
                                        workspace.cancel_connect(window, cx);
                                    },
                                )),
                            ],
                        )
                        .into_any_element(),
                    )
                }
                Some(ConnectionState::AwaitingHostKey { .. }) => Some(
                    empty_state(
                        format!("Verify Server Identity · {target_host}"),
                        vec![
                            text_button("cancel-host-key", "Cancel").on_click(cx.listener(
                                |workspace, _event, window, cx| {
                                    workspace.cancel_connect(window, cx);
                                },
                            )),
                        ],
                    )
                    .into_any_element(),
                ),
                Some(ConnectionState::Disconnected {
                    reason: macsftp_core::DisconnectReason::Error(error),
                }) if error.code == macsftp_core::ErrorCode::LocalNetworkPermissionDenied => {
                    Some({
                        // The hint about System Settings is the point of this state,
                        // so it joins the message on the detail line rather than
                        // crowding the title with an em dash.
                        let mut detail = error.message.clone();
                        if let Some(hint) = error.detail.as_deref().filter(|hint| !hint.is_empty())
                        {
                            detail.push(' ');
                            detail.push_str(hint);
                        }
                        empty_state(
                            error.title.clone(),
                            vec![
                                open_local_network_settings_button("open-local-network-settings"),
                                connect_button("retry-connect-remote", "Try Again"),
                            ],
                        )
                        .detail(detail)
                        .into_any_element()
                    })
                }
                // Mid-session disconnects carry a classified cause (server
                // hung up vs network went silent vs other transport error);
                // show it so users know whether reconnecting is likely to
                // help. Buttons stay identical to the generic disconnect.
                Some(ConnectionState::Disconnected {
                    reason: macsftp_core::DisconnectReason::Error(error),
                }) => Some(remote_empty_with_recents(
                    Some(error.title.clone().into()),
                    Some(error.message.clone().into()),
                    vec![
                        connect_button("reconnect-remote", "Reconnect (⌘⇧R)").into_any_element(),
                        edit_connection_button("edit-connection-disconnected").into_any_element(),
                    ],
                    window,
                    cx,
                )),
                Some(ConnectionState::Disconnected { .. }) => Some(remote_empty_with_recents(
                    Some("Disconnected".into()),
                    None,
                    vec![
                        connect_button("reconnect-remote", "Reconnect (⌘⇧R)").into_any_element(),
                        edit_connection_button("edit-connection-disconnected").into_any_element(),
                    ],
                    window,
                    cx,
                )),
                Some(ConnectionState::Failed { error }) => Some(
                    empty_state(
                        error.title.clone(),
                        vec![
                            connect_button("retry-connect-remote", "Try Again").primary(true),
                            edit_connection_button("edit-connection-failed"),
                        ],
                    )
                    .detail(error.message.clone())
                    .into_any_element(),
                ),
                Some(ConnectionState::Connected { .. }) => remote_error.as_ref().map(|error| {
                    empty_state(
                        error.title.clone(),
                        vec![retry_directory_button("retry-remote-directory")],
                    )
                    .detail(error.message.clone())
                    .into_any_element()
                }),
                None => None,
            }
        } else {
            local_error.as_ref().map(|error| {
                empty_state(error.title.clone(), vec![])
                    .detail(error.message.clone())
                    .into_any_element()
            })
        };

        let list: gpui_kit::AnyElement = if let Some(placeholder) = connection_placeholder {
            placeholder
        } else if entry_count == 0 && is_remote_refreshing {
            loading_state("Loading files…", window, cx).into_any_element()
        } else if entry_count == 0 && !self.filter_query(side).is_empty() {
            empty_state("No matching items", vec![]).into_any_element()
        } else if entry_count == 0 {
            empty_state("This folder is empty", vec![]).into_any_element()
        } else {
            let workspace = cx.entity();
            let mut list = uniform_list(
                list_container_id,
                entry_count,
                move |visible_range, _window, cx| {
                    let workspace_view = workspace.read(cx);
                    let Some(tab) = workspace_view.state.tabs.active_tab() else {
                        return Vec::new();
                    };
                    let selected_paths = &tab.selection.selected_paths;
                    let selected_set: HashSet<&str> = selected_paths
                        .iter()
                        .map(|path| match path {
                            EntryPath::Local(local_path) => local_path.as_str(),
                            EntryPath::Remote(remote_path) => remote_path.as_str(),
                        })
                        .collect();
                    let show_hidden = workspace_view.show_hidden_files(side, cx);
                    let query = workspace_view.filter_query(side);
                    let is_identity = query.is_empty() && show_hidden;
                    let real_indices = if is_identity {
                        Vec::new()
                    } else {
                        workspace_view.visible_indices(side, cx)
                    };

                    visible_range
                        .filter_map(|visible_index| {
                            let real_index = if is_identity {
                                visible_index
                            } else {
                                *real_indices.get(visible_index)?
                            };
                            let (model, drag_item) = match side {
                                PaneSide::Local => {
                                    let entry = tab.local.entries.get(real_index)?;
                                    (
                                        FileRowModel {
                                            name: entry.name.clone().into(),
                                            kind: entry.kind,
                                            is_hidden: entry.is_hidden
                                                || entry.name.starts_with('.'),
                                            selected: selected_set.contains(entry.path.as_str()),
                                            size_label: format_size_label(entry.kind, entry.size),
                                            modified_label: format_timestamp(entry.modified_at),
                                        },
                                        EntryPath::Local(entry.path.clone()),
                                    )
                                }
                                PaneSide::Remote => {
                                    let entry = tab.remote.entries.get(real_index)?;
                                    let is_dirty =
                                        cx.resources().edit_sessions.sessions().any(|session| {
                                            session.tab_id == tab.id
                                                && (session.remote_path == entry.path
                                                    || session.io_path == entry.path)
                                                && session.local_modified
                                        });
                                    let display_name = if is_dirty {
                                        format!("● {}", entry.name)
                                    } else {
                                        entry.name.clone()
                                    };
                                    (
                                        FileRowModel {
                                            name: display_name.into(),
                                            kind: entry.kind,
                                            is_hidden: entry.name.starts_with('.'),
                                            selected: selected_set.contains(entry.path.as_str()),
                                            size_label: format_size_label(entry.kind, entry.size),
                                            modified_label: format_timestamp(entry.modified_at),
                                        },
                                        EntryPath::Remote(entry.path.clone()),
                                    )
                                }
                            };
                            let workspace = workspace.clone();
                            let menu_workspace = workspace.clone();
                            Some(
                                file_row(("file-row", visible_index), model, cx)
                                    .on_click(move |event, window, cx| {
                                        workspace.update(cx, |workspace, cx| {
                                            workspace.on_row_clicked(
                                                side,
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
                                                    side,
                                                    Some(visible_index),
                                                    event.position,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    )
                                    .on_drag(
                                        DragPayload::new(drag_item.clone(), side, selected_paths),
                                        |value: &DragPayload, _position, _window, cx| {
                                            let label = if value.paths.len() > 1 {
                                                format!("{} items", value.paths.len())
                                            } else {
                                                match &value.path {
                                                    EntryPath::Local(p) => {
                                                        std::path::Path::new(p.as_str())
                                                            .file_name()
                                                            .map(|n| {
                                                                n.to_string_lossy().to_string()
                                                            })
                                                    }
                                                    EntryPath::Remote(p) => {
                                                        std::path::Path::new(p.as_str())
                                                            .file_name()
                                                            .map(|n| {
                                                                n.to_string_lossy().to_string()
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
            .track_scroll(self.scroll_handle(side))
            .h_full()
            .w_full()
            .px(px(4.0));
            list.style().scrollbar_width = Some(px(0.0).into());
            list.into_any_element()
        };

        // The panes share the content area by flex weight, so the divider's
        // ratio decides how much each side gets (see `pane_split`). The three
        // flex properties together are what `flex_1()` does: the grow factor
        // carries the ratio, and shrink 1 with a zero basis keeps both panes
        // collapsible instead of letting a long path push the other one out.
        div()
            .flex()
            .flex_col()
            .flex_grow(self.pane_split_weight(side, window.viewport_size().width))
            .flex_shrink_1()
            .flex_basis(gpui_kit::relative(0.0))
            .min_w_0()
            .key_context("FilePane")
            .track_focus(self.pane_focus(side))
            .on_key_down(cx.listener(move |workspace, event, window, cx| {
                if workspace
                    .modal_inputs
                    .inline_edit
                    .as_ref()
                    .is_some_and(|edit| edit.side == side)
                {
                    workspace.handle_inline_edit_key(event, window, cx);
                    return;
                }
                if workspace.pane_focus(side).is_focused(window) {
                    workspace.handle_type_select_key(side, event, window, cx);
                }
            }))
            // No right border on the local pane: the divider between the panes
            // draws the separator now, and both would read as a double rule.
            .id(if side == PaneSide::Local {
                "local-file-pane"
            } else {
                "remote-file-pane"
            })
            .debug_selector(move || {
                if side == PaneSide::Local {
                    "local-file-pane".into()
                } else {
                    "remote-file-pane".into()
                }
            })
            .on_mouse_up(
                gpui_kit::MouseButton::Right,
                cx.listener(
                    move |workspace, event: &gpui_kit::MouseUpEvent, window, cx| {
                        // Rows consume their own right clicks; anything that
                        // reaches the pane is a blank-area menu.
                        workspace.show_file_context_menu(side, None, event.position, window, cx);
                    },
                ),
            )
            .on_drop(cx.listener(
                move |workspace, payload: &DragPayload, _window, cx| match side {
                    PaneSide::Remote => {
                        let sources = payload.local_sources();
                        if !sources.is_empty() {
                            workspace.begin_upload(sources, cx);
                        }
                    }
                    PaneSide::Local => {
                        let sources = payload.remote_sources();
                        if !sources.is_empty() {
                            workspace.begin_download(sources, cx);
                        }
                    }
                },
            ))
            .child(path_bar)
            .child(file_table_header(&sort, cx, {
                let entity = cx.entity();
                move |field, _window, cx| {
                    entity.update(cx, |workspace, cx| {
                        workspace.apply_sort_field(field, cx);
                    });
                }
            }))
            .when(self.pane_filter(side).is_active(), |pane| {
                let filter = self.pane_filter(side);
                let matched = entry_count;
                let total_after_hidden = self.count_after_hidden(side, cx);
                let explicit_focus = filter.explicit_focus;
                let query_display = filter.query.clone();
                let filter_field_id = if side == PaneSide::Local {
                    "local-filter-input"
                } else {
                    "remote-filter-input"
                };
                let clear_id = if side == PaneSide::Local {
                    "local-filter-clear"
                } else {
                    "remote-filter-clear"
                };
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
                                        if side == PaneSide::Local {
                                            TextInputTarget::LocalFilter
                                        } else {
                                            TextInputTarget::RemoteFilter
                                        },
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
                                    workspace.clear_filter(side);
                                    workspace.focus_pane(side, window, cx);
                                    cx.notify();
                                }),
                            ),
                        ),
                )
            })
            .when(inline_edit_active, |pane| {
                let edit = self
                    .modal_inputs
                    .inline_edit
                    .as_ref()
                    .expect("checked active");
                let label = match &edit.kind {
                    crate::workspace::file_ops::InlineEditKind::Rename { .. } => "Rename",
                    crate::workspace::file_ops::InlineEditKind::NewFolder { .. } => "New Folder",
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
                        if side == PaneSide::Local {
                            "local-inline-edit"
                        } else {
                            "remote-inline-edit"
                        },
                        cx,
                    )))
                    .child(
                        text_button(
                            if side == PaneSide::Local {
                                "local-inline-ok"
                            } else {
                                "remote-inline-ok"
                            },
                            "Confirm",
                        )
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.submit_inline_edit(window, cx);
                            },
                        )),
                    )
                    .child(
                        text_button(
                            if side == PaneSide::Local {
                                "local-inline-cancel"
                            } else {
                                "remote-inline-cancel"
                            },
                            "Cancel",
                        )
                        .on_click(cx.listener(
                            |workspace, _event, _window, cx| {
                                workspace.cancel_inline_edit(cx);
                            },
                        )),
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
                    .id(if side == PaneSide::Local {
                        "local-file-list"
                    } else {
                        "remote-file-list"
                    })
                    .role(Role::List)
                    .aria_label(if side == PaneSide::Local {
                        "Local files"
                    } else {
                        "Remote files"
                    })
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .debug_selector(move || format!("{list_container_id}-viewport"))
                    .child(list)
                    .child(macsftp_ui::Scrollbar::vertical_uniform(
                        if side == PaneSide::Local {
                            "local-file-scrollbar"
                        } else {
                            "remote-file-scrollbar"
                        },
                        self.scroll_handle(side),
                        self.pane_scrollbar(side),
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
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .child(
                    div()
                        .w(px(340.0))
                        .p_5()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .rounded(theme.sizes.modal_radius)
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .shadow(theme.shadow_modal())
                        .child(mark)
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
                        )
                        .child(
                            div()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child("Browse and transfer server files from your Mac."),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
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
