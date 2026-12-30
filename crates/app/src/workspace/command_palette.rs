//! Command palette overlay: open/filter/navigate/execute explicit registry ids.

use crate::workspace::TextInputTarget;

use gpui_kit::{
    Context, IntoElement, KeyDownEvent, ParentElement, SharedString, Styled, Window, div,
    prelude::*, px,
};
use macsftp_core::ConnectionState;
use macsftp_ui::{ActiveTheme, TextRoleExt};

use crate::palette_commands::{PaletteCommand, PaletteContext, filter_palette_commands};
use crate::workspace::Workspace;
use crate::workspace::overlay::OverlayFade;

impl Workspace {
    pub(crate) fn palette_context(&self) -> PaletteContext {
        let focused_pane = self.state.pane(self.state.focused_slot);
        PaletteContext {
            has_tabs: !focused_pane.is_empty(),
            has_active_tab: focused_pane.active_tab_id().is_some(),
            focused_remote_connected: self.focused_tab().is_some_and(|tab| {
                tab.remote().is_some_and(|remote| {
                    matches!(remote.connection, ConnectionState::Connected { .. })
                })
            }),
            can_transfer_between_panes: self.can_transfer_between_active_panes(),
            local_remote_transfer_ready: self.active_connected_local_remote_pair().is_some(),
            can_compare_selected_files: self.can_compare_selected_files(),
        }
    }

    pub(crate) fn filtered_palette_commands(&self) -> Vec<&'static PaletteCommand> {
        filter_palette_commands(self.palette.input.value(), &self.palette_context())
    }

    pub(crate) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.top_overlay(cx),
            Some(
                crate::workspace::modals::OverlayKind::TransferConflict
                    | crate::workspace::modals::OverlayKind::HostKeyTrust
                    | crate::workspace::modals::OverlayKind::KeyboardInteractive
            )
        ) {
            return;
        }
        self.text_inputs.remove(&TextInputTarget::CommandPalette);
        self.palette.open = true;
        self.palette.input.clear();
        self.palette.selected = 0;
        window.focus(&self.modal_focus, cx);
        cx.notify();
    }

    pub(crate) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette.open = false;
        self.palette.input.clear();
        self.palette.selected = 0;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered_palette_commands().len();
        if count == 0 {
            self.palette.selected = 0;
            cx.notify();
            return;
        }
        let next = (self.palette.selected as isize + delta).rem_euclid(count as isize) as usize;
        self.palette.selected = next;
        cx.notify();
    }

    pub(crate) fn execute_palette_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hits = self.filtered_palette_commands();
        let Some(command) = hits.get(self.palette.selected) else {
            return;
        };
        let action = (command.action)();
        let workspace_focus = self.workspace_focus.clone();
        self.close_command_palette(window, cx);
        // Same path as the menu bar and the keymap: one action, one handler.
        // Deferred, because the handler is a listener on this same entity,
        // which GPUI cannot update while this update is still in progress.
        // The Workspace root, unlike the focused pane, renders on every surface.
        window.defer(cx, move |window, cx| {
            workspace_focus.dispatch_action(action.as_ref(), window, cx);
        });
    }

    pub(crate) fn execute_palette_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette.selected = index;
        self.execute_palette_selected(window, cx);
    }

    pub(crate) fn handle_command_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.palette.open {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.execute_palette_selected(window, cx);
            return;
        }
        if keystroke.key == "up" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.move_palette_selection(-1, cx);
            return;
        }
        if keystroke.key == "down" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.move_palette_selection(1, cx);
        }
    }

    pub(crate) fn render_command_palette(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample("command-palette", self.palette.open, window, cx);
        if !self.palette.open {
            return None;
        }
        let theme = cx.theme().clone();
        let commands = self.filtered_palette_commands();
        let selected = if commands.is_empty() {
            0
        } else {
            self.palette.selected.min(commands.len() - 1)
        };

        let has_results = !commands.is_empty();
        let transfers_open = self.transfer_drawer.open;
        let rows = commands.into_iter().enumerate().map(|(index, command)| {
            let is_selected = index == selected;
            let title: SharedString = if command.id == "ShowTransferDrawer" {
                if transfers_open {
                    "Hide Transfers"
                } else {
                    "Show Transfers"
                }
            } else {
                command.title
            }
            .into();
            let keybinding = command.keybinding.map(SharedString::from);
            let background = if is_selected {
                theme.colors.element_selected
            } else {
                theme.colors.elevated_surface
            };
            let hover_background = theme.colors.element_hover;

            div()
                .id(("palette-row", index))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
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
                    workspace.execute_palette_at(index, window, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_role(
                            &theme,
                            if is_selected {
                                theme.typography.body_medium
                            } else {
                                theme.typography.body
                            },
                        )
                        .text_color(theme.colors.text)
                        .child(title),
                )
                .when_some(keybinding, |row, binding| {
                    row.child(
                        div()
                            .flex_none()
                            .text_right()
                            .px(px(6.0))
                            .py(px(4.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(theme.colors.border)
                            .bg(theme.colors.surface)
                            .text_role(&theme, theme.typography.shortcut)
                            .text_color(theme.colors.text_muted)
                            .child(binding),
                    )
                })
        });

        let top_padding = px(48.0);
        let max_palette_height = (window.viewport_size().height - top_padding - px(32.0))
            .min(px(420.0))
            .max(px(240.0));

        Some(
            div()
                .id("command-palette-scrim")
                .debug_selector(|| "command-palette-scrim".into())
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_start()
                .justify_center()
                .pt(top_padding)
                .px(px(16.0))
                .bg(theme.scrim())
                .opacity(fade.opacity())
                .on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|workspace, _event, window, cx| {
                        workspace.close_command_palette(window, cx);
                    }),
                )
                .child(
                    div()
                        .id("command-palette-card")
                        .debug_selector(|| "command-palette-card".into())
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .key_context("CommandPalette")
                        .capture_action(cx.listener(
                            |workspace, _: &gpui_kit::base::input::MoveUp, _window, cx| {
                                cx.stop_propagation();
                                workspace.move_palette_selection(-1, cx);
                            },
                        ))
                        .capture_action(cx.listener(
                            |workspace, _: &gpui_kit::base::input::MoveDown, _window, cx| {
                                cx.stop_propagation();
                                workspace.move_palette_selection(1, cx);
                            },
                        ))
                        .track_focus(&self.modal_focus)
                        .on_key_down(cx.listener(Self::handle_command_palette_key))
                        .flex()
                        .flex_col()
                        .w_full()
                        .max_w(px(560.0))
                        .max_h(max_palette_height)
                        .overflow_hidden()
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .rounded(theme.sizes.modal_radius)
                        .shadow(theme.shadow_popover())
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .p(px(16.0))
                                .border_b_1()
                                .border_color(theme.colors.border)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_role(&theme, theme.typography.title)
                                                .text_color(theme.colors.text)
                                                .child("Find an Action"),
                                        )
                                        .child(
                                            div()
                                                .text_role(&theme, theme.typography.shortcut)
                                                .text_color(theme.colors.text_muted)
                                                .child("⌘⇧P"),
                                        ),
                                )
                                .child(self.render_text_input(
                                    TextInputTarget::CommandPalette,
                                    "command-palette-input",
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .p(px(8.0))
                                .child({
                                    let list = div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .when(has_results, |list| list.children(rows))
                                        .when(!has_results, |list| {
                                            list.child(
                                                div()
                                                    .px(px(12.0))
                                                    .py(px(16.0))
                                                    .text_role(&theme, theme.typography.body)
                                                    .text_color(theme.colors.text_muted)
                                                    .child("No matching actions"),
                                            )
                                        });
                                    macsftp_ui::scroll_area(
                                        "command-palette-results",
                                        list,
                                        self.palette_scroll(),
                                        self.palette_scrollbar(),
                                        window,
                                        cx,
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_none()
                                .px_3()
                                .py_2()
                                .bg(theme.colors.surface)
                                .border_t_1()
                                .border_color(theme.colors.border)
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child("↑↓ to select · Enter to run · Esc to close"),
                        ),
                )
                .into_any_element(),
        )
    }
}
