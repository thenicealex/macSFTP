use std::path::Path;

use gpui_kit::base::Button;
use gpui_kit::{
    Context, Div, ElementId, FontWeight, Hsla, IntoElement, KeyDownEvent, ParentElement,
    SharedString, Stateful, Styled, Window, div, hsla, px, rgb,
};
use macsftp_core::{
    AppCommand, AuthMethodKind, ConflictDecision, ConflictDecisionCommand, ConflictRequestId,
    ConnectionState, DisconnectReason, HostKeyDecisionCommand, HostKeyPrompt,
    KeyboardInteractivePrompt, KeyboardInteractiveRequestId, KeyboardInteractiveResponse,
    LocalPath, ModalRequest, ModalRequestId, PaneSlot, PaneTarget, RemotePath, TabId, Timestamp,
    TransferConflictPrompt, TransferEndpoint, TrustRequestId,
};
use macsftp_ui::{
    ActiveTheme, Appearance, IconName, InputKeyResult, InputState, TextFieldModel, TextRoleExt,
    Theme, copy_name, format_size, format_timestamp, icon, icon_button, plain_text_field,
    text_button, text_field,
};

use crate::resources::{ActiveResources, ActiveTransfers};
use crate::workspace::connect_form::*;
use crate::workspace::helpers::*;
use crate::workspace::overlay::OverlayFade;
use crate::workspace::profiles::{SettingsSection, profile_list_label};
use crate::workspace::view_state::KeyboardInteractiveUi;
use crate::workspace::*;
use macsftp_core::HistoryOp;

/// Formatted metadata lines and relative recency badge for the transfer conflict modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConflictComparisonSummary {
    pub(crate) existing_line: String,
    pub(crate) incoming_line: String,
    pub(crate) incoming_badge: Option<&'static str>,
}

/// Format existing (destination) and incoming (source) file metadata using full
/// `YYYY-MM-DD HH:MM` UTC timestamps and compare whole-second mtimes.
pub(crate) fn conflict_comparison_summary(
    source_size: Option<u64>,
    source_modified_at: Option<Timestamp>,
    dest_size: Option<u64>,
    dest_modified_at: Option<Timestamp>,
) -> ConflictComparisonSummary {
    let format_meta = |size: Option<u64>, modified_at: Option<Timestamp>| -> String {
        let mut parts = Vec::new();
        if size.is_some() {
            parts.push(format_size(size).to_string());
        }
        if modified_at.is_some() {
            parts.push(format_timestamp(modified_at).to_string());
        }
        if parts.is_empty() {
            "Details unavailable".to_string()
        } else {
            parts.join(" · ")
        }
    };

    let incoming_badge = match (source_modified_at, dest_modified_at) {
        (Some(source), Some(dest)) => {
            match source.truncated_to_secs().cmp(&dest.truncated_to_secs()) {
                std::cmp::Ordering::Greater => Some("Newer"),
                std::cmp::Ordering::Less => Some("Older"),
                std::cmp::Ordering::Equal => Some("Same time"),
            }
        }
        _ => None,
    };

    ConflictComparisonSummary {
        existing_line: format_meta(dest_size, dest_modified_at),
        incoming_line: format_meta(source_size, source_modified_at),
        incoming_badge,
    }
}

pub(crate) fn modal_scrim(id: &'static str, theme: &Theme, opacity: f32) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.0))
        .bg(theme.scrim())
        .opacity(opacity)
}

pub(crate) fn modal_card(theme: &Theme, width: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(16.0))
        .w_full()
        .max_w(px(width))
        .p(px(24.0))
        .bg(theme.colors.elevated_surface)
        .border_1()
        .border_color(theme.colors.border)
        .rounded(theme.sizes.modal_radius)
        .shadow(theme.shadow_modal())
}

pub(crate) fn modal_title(theme: &Theme, title: impl Into<SharedString>) -> Div {
    div()
        .text_role(theme, theme.typography.title)
        .text_color(theme.colors.text)
        .child(title.into())
}

pub(crate) fn modal_secondary_text(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .text_role(theme, theme.typography.secondary)
        .text_color(theme.colors.text_muted)
        .child(text.into())
}

pub(crate) fn modal_action_row(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_wrap()
        .justify_end()
        .items_center()
        .gap(px(8.0))
        .pt(px(16.0))
        .border_t_1()
        .border_color(theme.colors.border)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeModalButtonRole {
    Secondary,
    Primary,
    Destructive,
}

pub(crate) fn native_modal_card(theme: &Theme, width: f32) -> Div {
    let (card_bg, card_border): (Hsla, Hsla) = match theme.appearance {
        Appearance::Light => (rgb(0xf4f4f5).into(), hsla(0.0, 0.0, 0.0, 0.08)),
        Appearance::Dark => (theme.colors.elevated_surface, hsla(0.0, 0.0, 1.0, 0.10)),
    };
    div()
        .flex()
        .flex_col()
        .w_full()
        .max_w(px(width))
        .pt(px(22.0))
        .pb(px(18.0))
        .px(px(20.0))
        .bg(card_bg)
        .border_1()
        .border_color(card_border)
        .rounded(px(16.0))
        .shadow(theme.shadow_modal())
}

pub(crate) fn native_modal_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    role: NativeModalButtonRole,
    theme: &Theme,
) -> Button {
    let label = label.into();
    let (bg, border, hover_bg, active_bg, text_color): (Hsla, Hsla, Hsla, Hsla, Hsla) =
        match (theme.appearance, role) {
            (Appearance::Light, NativeModalButtonRole::Secondary) => (
                rgb(0xe5e5e7).into(),
                hsla(0.0, 0.0, 0.0, 0.06),
                rgb(0xdcdce0).into(),
                rgb(0xd1d1d6).into(),
                theme.colors.text,
            ),
            (Appearance::Dark, NativeModalButtonRole::Secondary) => (
                hsla(0.0, 0.0, 1.0, 0.12),
                hsla(0.0, 0.0, 1.0, 0.08),
                hsla(0.0, 0.0, 1.0, 0.17),
                hsla(0.0, 0.0, 1.0, 0.22),
                theme.colors.text,
            ),
            (Appearance::Light, NativeModalButtonRole::Primary) => (
                theme.colors.accent,
                hsla(0.0, 0.0, 0.0, 0.08),
                rgb(0x1d4ed8).into(),
                rgb(0x1e40af).into(),
                theme.colors.text_on_accent,
            ),
            (Appearance::Dark, NativeModalButtonRole::Primary) => (
                theme.colors.accent,
                hsla(0.0, 0.0, 1.0, 0.10),
                rgb(0x2563eb).into(),
                rgb(0x1d4ed8).into(),
                theme.colors.text_on_accent,
            ),
            (Appearance::Light, NativeModalButtonRole::Destructive) => (
                rgb(0xff3b30).into(),
                hsla(0.0, 0.0, 0.0, 0.08),
                rgb(0xf2352b).into(),
                rgb(0xd92b22).into(),
                theme.colors.text_on_accent,
            ),
            (Appearance::Dark, NativeModalButtonRole::Destructive) => (
                rgb(0xff453a).into(),
                hsla(0.0, 0.0, 1.0, 0.10),
                rgb(0xf23c32).into(),
                rgb(0xd92f26).into(),
                theme.colors.text_on_accent,
            ),
        };
    let focused_border = theme.colors.border_focused;

    Button::new(id)
        .min_w(px(76.0))
        .h(px(34.0))
        .px(px(14.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .cursor_default()
        .text_role(theme, theme.typography.body_medium)
        .text_size(px(14.0))
        .text_color(text_color)
        .hover(move |style| style.bg(hover_bg))
        .active(move |style| style.bg(active_bg))
        .focus_visible(move |style| style.border_color(focused_border))
        .accessibility_label(label.clone())
        .child(div().truncate().child(label))
}

/// Every modal, sheet, surface, or popover that can sit above the file panes
/// and compete for Escape, surface switching, or pane keyboard input.
///
/// `ALL` defines Escape / z-order precedence (highest first). All cross-overlay
/// policies match exhaustively so adding a new overlay forces an explicit
/// classification for blocking and dismissal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayKind {
    CommandPalette,
    TabSwitcher,
    GoToPath,
    About,
    ProfileDeleteConfirm,
    SettingsSurface,
    EditConflict,
    DeleteConfirm,
    ChmodModal,
    DirectorySearchModal,
    InlineEdit,
    LargeEditConfirm,
    LargeCompareConfirm,
    LargePreviewConfirm,
    ConnectTailscalePicker,
    ConnectProfilePicker,
    ConnectForm,
    KeyboardInteractive,
    HostKeyTrust,
    TransferConflict,
}

impl OverlayKind {
    // Keep in exact reverse of `Workspace::render`'s bottom-to-top paint order
    // (`crates/app/src/workspace.rs`) so `top_overlay`, focus routing, and
    // Escape dismissal always target the visually topmost overlay.
    const ALL: [Self; 20] = [
        Self::CommandPalette,
        Self::TabSwitcher,
        Self::About,
        Self::GoToPath,
        Self::EditConflict,
        Self::LargeEditConfirm,
        Self::LargeCompareConfirm,
        Self::LargePreviewConfirm,
        Self::ProfileDeleteConfirm,
        Self::DeleteConfirm,
        Self::ChmodModal,
        Self::DirectorySearchModal,
        Self::TransferConflict,
        Self::HostKeyTrust,
        Self::KeyboardInteractive,
        Self::ConnectTailscalePicker,
        Self::ConnectProfilePicker,
        Self::ConnectForm,
        Self::InlineEdit,
        Self::SettingsSurface,
    ];

    pub(crate) const fn blocks_surface_switch(self) -> bool {
        match self {
            Self::ConnectTailscalePicker
            | Self::ConnectProfilePicker
            | Self::ConnectForm
            | Self::KeyboardInteractive
            | Self::HostKeyTrust
            | Self::TransferConflict
            | Self::EditConflict
            | Self::DeleteConfirm
            | Self::ChmodModal
            | Self::DirectorySearchModal
            | Self::InlineEdit
            | Self::LargeEditConfirm
            | Self::LargeCompareConfirm
            | Self::LargePreviewConfirm
            | Self::GoToPath
            | Self::ProfileDeleteConfirm => true,
            Self::CommandPalette | Self::TabSwitcher | Self::About | Self::SettingsSurface => false,
        }
    }

    pub(crate) const fn blocks_pane_input(self) -> bool {
        match self {
            Self::CommandPalette
            | Self::TabSwitcher
            | Self::GoToPath
            | Self::About
            | Self::ProfileDeleteConfirm
            | Self::SettingsSurface
            | Self::EditConflict
            | Self::DeleteConfirm
            | Self::ChmodModal
            | Self::DirectorySearchModal
            | Self::InlineEdit
            | Self::LargeEditConfirm
            | Self::LargeCompareConfirm
            | Self::LargePreviewConfirm
            | Self::ConnectTailscalePicker
            | Self::ConnectProfilePicker
            | Self::ConnectForm
            | Self::KeyboardInteractive
            | Self::HostKeyTrust
            | Self::TransferConflict => true,
        }
    }

    pub(crate) const fn blocks_go_to_path(self) -> bool {
        match self {
            Self::ConnectTailscalePicker
            | Self::ConnectProfilePicker
            | Self::ConnectForm
            | Self::KeyboardInteractive
            | Self::HostKeyTrust
            | Self::TransferConflict
            | Self::EditConflict
            | Self::DeleteConfirm
            | Self::ChmodModal
            | Self::DirectorySearchModal
            | Self::InlineEdit
            | Self::LargeEditConfirm
            | Self::LargeCompareConfirm
            | Self::LargePreviewConfirm
            | Self::ProfileDeleteConfirm
            | Self::SettingsSurface => true,
            Self::CommandPalette | Self::TabSwitcher | Self::GoToPath | Self::About => false,
        }
    }
}

impl crate::workspace::Workspace {
    pub(crate) fn focus_edit_conflict_if_active(
        &self,
        tab_id: macsftp_core::TabId,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        if self.owns_tab(tab_id) && self.top_overlay(cx) == Some(OverlayKind::EditConflict) {
            window.focus(&self.modal_focus, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn edit_conflict_has_focus(
        &self,
        window: &gpui_kit::Window,
        cx: &gpui_kit::App,
    ) -> bool {
        self.top_overlay(cx) == Some(OverlayKind::EditConflict)
            && self.modal_focus.is_focused(window)
    }

    pub(crate) fn is_overlay_active(&self, kind: OverlayKind, cx: &gpui_kit::App) -> bool {
        match kind {
            OverlayKind::CommandPalette => self.palette.open,
            OverlayKind::TabSwitcher => self.tab_switcher.open,
            OverlayKind::GoToPath => self.go_to_path.open,
            OverlayKind::About => self.modal_inputs.about_open,
            OverlayKind::ProfileDeleteConfirm => self.settings.profile_delete_confirm.is_some(),
            OverlayKind::SettingsSurface => self.surface == WorkspaceSurface::Settings,
            OverlayKind::EditConflict => self.active_edit_conflict_session(cx).is_some(),
            OverlayKind::DeleteConfirm => self.modal_inputs.delete_confirm.is_some(),
            OverlayKind::ChmodModal => self.modal_inputs.chmod_modal.is_some(),
            OverlayKind::DirectorySearchModal => self.modal_inputs.directory_search.is_some(),
            OverlayKind::InlineEdit => self.modal_inputs.inline_edit.is_some(),
            OverlayKind::LargeEditConfirm => self.modal_inputs.large_edit_confirm.is_some(),
            OverlayKind::LargeCompareConfirm => self.modal_inputs.large_compare_confirm.is_some(),
            OverlayKind::LargePreviewConfirm => self.modal_inputs.large_preview_confirm.is_some(),
            OverlayKind::ConnectTailscalePicker => self
                .connect_form_ui
                .form
                .as_ref()
                .is_some_and(|form| form.tailscale_picker_open),
            OverlayKind::ConnectProfilePicker => self
                .connect_form_ui
                .form
                .as_ref()
                .is_some_and(|form| form.profile_picker_open),
            OverlayKind::ConnectForm => self.connect_form_ui.form.is_some(),
            OverlayKind::KeyboardInteractive => self.active_keyboard_interactive_prompt().is_some(),
            OverlayKind::HostKeyTrust => self.active_host_key_prompt().is_some(),
            OverlayKind::TransferConflict => self.active_transfer_conflict_prompt().is_some(),
        }
    }

    pub(crate) fn top_overlay(&self, cx: &gpui_kit::App) -> Option<OverlayKind> {
        OverlayKind::ALL
            .into_iter()
            .find(|&kind| self.is_overlay_active(kind, cx))
    }

    pub(crate) fn any_overlay_blocking(
        &self,
        predicate: fn(OverlayKind) -> bool,
        cx: &gpui_kit::App,
    ) -> bool {
        OverlayKind::ALL
            .into_iter()
            .any(|kind| predicate(kind) && self.is_overlay_active(kind, cx))
    }

    /// Return keyboard focus after a modal or overlay closes.
    ///
    /// Keeps focus on the next queued top-most overlay until the stack is
    /// empty; only then returns focus to the active file pane (or the
    /// workspace root when no tabs exist).
    pub(crate) fn restore_focus_after_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.top_overlay(cx) {
            Some(OverlayKind::CommandPalette) => {
                if self
                    .text_inputs
                    .contains_key(&TextInputTarget::CommandPalette)
                {
                    self.focus_text_input(TextInputTarget::CommandPalette, window, cx);
                } else {
                    window.focus(&self.modal_focus, cx);
                }
            }
            Some(OverlayKind::GoToPath) => {
                if self.text_inputs.contains_key(&TextInputTarget::GoToPath) {
                    self.focus_text_input(TextInputTarget::GoToPath, window, cx);
                } else {
                    window.focus(&self.modal_focus, cx);
                }
            }
            Some(OverlayKind::ChmodModal) => {
                if self.text_inputs.contains_key(&TextInputTarget::ChmodOctal) {
                    self.focus_text_input(TextInputTarget::ChmodOctal, window, cx);
                } else {
                    window.focus(&self.modal_focus, cx);
                }
            }
            Some(OverlayKind::DirectorySearchModal) => {
                if self
                    .text_inputs
                    .contains_key(&TextInputTarget::DirectorySearchQuery)
                {
                    self.focus_text_input(TextInputTarget::DirectorySearchQuery, window, cx);
                } else {
                    window.focus(&self.modal_focus, cx);
                }
            }
            Some(OverlayKind::InlineEdit) => {
                if self.text_inputs.contains_key(&TextInputTarget::InlineEdit) {
                    self.focus_text_input(TextInputTarget::InlineEdit, window, cx);
                } else if let Some(edit) = &self.modal_inputs.inline_edit {
                    window.focus(self.pane_focus(edit.slot), cx);
                } else {
                    window.focus(&self.modal_focus, cx);
                }
            }
            Some(OverlayKind::ConnectProfilePicker) => {
                if let Some(form) = self.connect_form_ui.form.as_ref()
                    && let Some(input) = form.inputs.get(&ConnectField::ProfileFilter)
                {
                    input.focus(window, cx);
                } else {
                    window.focus(&self.connect_form_ui.focus, cx);
                }
            }
            Some(OverlayKind::ConnectForm | OverlayKind::ConnectTailscalePicker) => {
                self.focus_connect_field(window, cx);
            }
            Some(OverlayKind::SettingsSurface) => {
                window.focus(&self.workspace_focus, cx);
            }
            Some(
                OverlayKind::TabSwitcher
                | OverlayKind::About
                | OverlayKind::ProfileDeleteConfirm
                | OverlayKind::EditConflict
                | OverlayKind::DeleteConfirm
                | OverlayKind::LargeEditConfirm
                | OverlayKind::LargeCompareConfirm
                | OverlayKind::LargePreviewConfirm
                | OverlayKind::KeyboardInteractive
                | OverlayKind::HostKeyTrust
                | OverlayKind::TransferConflict,
            ) => {
                window.focus(&self.modal_focus, cx);
            }
            None => {
                if self.state.pane(self.state.focused_slot).is_empty() {
                    window.focus(&self.workspace_focus, cx);
                } else {
                    self.focus_pane(self.state.focused_slot, window, cx);
                }
            }
        }
    }

    pub(crate) fn drain_expired_modals(&mut self) -> bool {
        let expired = self.state.drain_expired_modals();
        for modal in &expired {
            if let ModalRequest::KeyboardInteractive(prompt) = modal {
                self.modal_inputs
                    .keyboard_interactive
                    .remove(&prompt.request_id);
            }
        }
        !expired.is_empty()
    }

    pub(crate) fn has_transfer_conflict_modal(&self, request_id: ConflictRequestId) -> bool {
        self.state
            .modals
            .active
            .iter()
            .any(|modal| modal.request_id() == Some(ModalRequestId::Conflict(request_id)))
    }

    pub(crate) fn present_transfer_conflict(
        &mut self,
        prompt: TransferConflictPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_transfer_conflict_modal(prompt.request_id) {
            return;
        }
        self.deferred_transfer_conflicts.remove(&prompt.request_id);
        if self.palette.open {
            self.palette.open = false;
            self.palette.input.clear();
            self.palette.selected = 0;
        }
        let request_id = prompt.request_id;
        let default_rename = copy_name(&prompt.destination);
        self.state
            .modals
            .active
            .push(ModalRequest::TransferConflict(prompt));
        self.modal_inputs.conflict_apply_to_all = false;
        self.modal_inputs.conflict_rename.set_value(default_rename);
        self.modal_inputs.conflict_rename_error = None;
        self.modal_inputs.conflict_rename_expanded = false;
        if self.top_overlay(cx) == Some(OverlayKind::TransferConflict)
            && self
                .active_transfer_conflict_prompt()
                .is_some_and(|active| active.request_id == request_id)
        {
            window.focus(&self.modal_focus, cx);
        }
        cx.notify();
    }

    /// Visible active tabs in modal resolution priority order:
    /// focused pane's active tab first, then opposite pane's active tab.
    pub(crate) fn visible_tab_ids_by_priority(&self) -> [Option<TabId>; 2] {
        [
            self.state.pane(self.state.focused_slot).active_tab_id(),
            self.state
                .pane(self.state.focused_slot.opposite())
                .active_tab_id(),
        ]
    }

    /// Context subtitle identifying which pane/host a session-bound modal targets.
    pub(crate) fn modal_target_context(&self, tab_id: TabId) -> Option<SharedString> {
        let (slot, tab) = self.state.locate_tab(tab_id)?;
        let pane_label = match slot {
            PaneSlot::Left => "Left pane",
            PaneSlot::Right => "Right pane",
        };
        if tab.title.is_empty() {
            Some(SharedString::from(pane_label))
        } else {
            Some(SharedString::from(format!("{pane_label} · {}", tab.title)))
        }
    }

    pub(crate) fn active_host_key_prompt(&self) -> Option<&HostKeyPrompt> {
        for tab_id in self.visible_tab_ids_by_priority().into_iter().flatten() {
            if let Some(prompt) =
                self.state
                    .modals
                    .active
                    .iter()
                    .rev()
                    .find_map(|modal| match modal {
                        ModalRequest::HostKey(prompt) if prompt.tab_id == tab_id => Some(prompt),
                        _ => None,
                    })
            {
                return Some(prompt);
            }
        }
        None
    }

    pub(crate) fn active_keyboard_interactive_prompt(&self) -> Option<&KeyboardInteractivePrompt> {
        for tab_id in self.visible_tab_ids_by_priority().into_iter().flatten() {
            if let Some(prompt) =
                self.state
                    .modals
                    .active
                    .iter()
                    .rev()
                    .find_map(|modal| match modal {
                        ModalRequest::KeyboardInteractive(prompt)
                            if prompt.scope.tab_id == tab_id =>
                        {
                            Some(prompt)
                        }
                        _ => None,
                    })
            {
                return Some(prompt);
            }
        }
        None
    }
    pub(crate) fn active_transfer_conflict_prompt(&self) -> Option<&TransferConflictPrompt> {
        self.state
            .modals
            .active
            .iter()
            .rev()
            .find_map(|modal| match modal {
                ModalRequest::TransferConflict(prompt) => Some(prompt),
                _ => None,
            })
    }
    /// Whether replacing the workspace surface (Settings, About) is allowed.
    /// Any active modal owns input; switching under it would strand the modal.
    pub(crate) fn can_switch_surface(&self, cx: &gpui_kit::App) -> bool {
        !self.any_overlay_blocking(OverlayKind::blocks_surface_switch, cx)
    }
    pub(crate) fn remove_modal(&mut self, request_id: TrustRequestId) {
        self.state
            .modals
            .active
            .retain(|modal| modal.request_id() != Some(ModalRequestId::Trust(request_id)));
    }
    fn remove_keyboard_interactive_modal(&mut self, request_id: KeyboardInteractiveRequestId) {
        self.state.modals.active.retain(|modal| {
            modal.request_id() != Some(ModalRequestId::KeyboardInteractive(request_id))
        });
        self.modal_inputs.keyboard_interactive.remove(&request_id);
    }

    pub(crate) fn present_keyboard_interactive(
        &mut self,
        prompt: KeyboardInteractivePrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .state
            .modals
            .find_request(ModalRequestId::KeyboardInteractive(prompt.request_id))
            .is_some()
        {
            return;
        }
        let request_id = prompt.request_id;
        self.modal_inputs
            .keyboard_interactive
            .insert(request_id, KeyboardInteractiveUi::from_prompt(&prompt));
        self.state
            .modals
            .active
            .push(ModalRequest::KeyboardInteractive(prompt));
        if self.top_overlay(cx) == Some(OverlayKind::KeyboardInteractive)
            && self
                .active_keyboard_interactive_prompt()
                .is_some_and(|active| active.request_id == request_id)
        {
            window.focus(&self.modal_focus, cx);
        }
        cx.notify();
    }

    pub(crate) fn submit_keyboard_interactive(
        &mut self,
        request_id: KeyboardInteractiveRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.modal_inputs.keyboard_interactive.get(&request_id) else {
            return;
        };
        let responses = input
            .inputs
            .iter()
            .map(|input| input.value().to_string())
            .collect();
        if !self.send_command(
            AppCommand::RespondKeyboardInteractive(KeyboardInteractiveResponse {
                request_id,
                responses,
            }),
            cx,
        ) {
            return;
        }
        self.remove_keyboard_interactive_modal(request_id);
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_keyboard_interactive(
        &mut self,
        request_id: KeyboardInteractiveRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.send_command(AppCommand::CancelKeyboardInteractive { request_id }, cx) {
            return;
        }
        self.remove_keyboard_interactive_modal(request_id);
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }
    pub(crate) fn remove_conflict_modal(
        &mut self,
        request_id: ConflictRequestId,
        cx: &mut Context<Self>,
    ) {
        self.state
            .modals
            .active
            .retain(|modal| modal.request_id() != Some(ModalRequestId::Conflict(request_id)));
        cx.remove_transfer_conflict(request_id);
        self.modal_inputs.conflict_rename_error = None;
        self.modal_inputs.conflict_rename_expanded = false;
        self.modal_inputs.conflict_apply_to_all = false;
        if let Some(default_name) = self
            .active_transfer_conflict_prompt()
            .map(|prompt| copy_name(&prompt.destination))
        {
            self.modal_inputs.conflict_rename.set_value(default_name);
        } else {
            self.modal_inputs.conflict_rename.clear();
        }
    }
    pub(crate) fn resolve_transfer_conflict(
        &mut self,
        prompt: &TransferConflictPrompt,
        decision: ConflictDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.send_command(
            AppCommand::ResolveTransferConflict(ConflictDecisionCommand {
                plan_id: prompt.plan_id,
                request_id: prompt.request_id,
                decision,
            }),
            cx,
        ) {
            return;
        }
        self.deferred_transfer_conflicts.remove(&prompt.request_id);
        self.remove_conflict_modal(prompt.request_id, cx);
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    /// Hide the conflict sheet without deciding. The job stays waiting, and
    /// the user can reopen the same request from the transfer row.
    pub(crate) fn defer_transfer_conflict(
        &mut self,
        request_id: ConflictRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .modals
            .active
            .retain(|modal| modal.request_id() != Some(ModalRequestId::Conflict(request_id)));
        self.deferred_transfer_conflicts.insert(request_id);
        self.modal_inputs.conflict_rename_error = None;
        self.modal_inputs.conflict_rename_expanded = false;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn has_deferred_transfer_conflict(&self, request_id: ConflictRequestId) -> bool {
        self.deferred_transfer_conflicts.contains(&request_id)
    }

    pub(crate) fn reopen_transfer_conflict(
        &mut self,
        request_id: ConflictRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conflict) = cx.transfers().find_conflict(request_id).cloned() else {
            return;
        };
        self.present_transfer_conflict(
            crate::event_coordinator::conflict_prompt(conflict),
            window,
            cx,
        );
    }
    pub(crate) fn submit_transfer_rename(
        &mut self,
        apply_to_all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.active_transfer_conflict_prompt().cloned() else {
            return;
        };
        let new_name = self.modal_inputs.conflict_rename.value().trim().to_string();
        if new_name.is_empty() || new_name == "." || new_name == ".." || new_name.contains('/') {
            self.modal_inputs.conflict_rename_error =
                Some("Enter a name without slashes. Don’t use “.” or “..” as the name.".into());
            cx.notify();
            return;
        }

        self.resolve_transfer_conflict(
            &prompt,
            ConflictDecision::Rename {
                new_name,
                apply_to_all,
            },
            window,
            cx,
        );
    }
    pub(crate) fn handle_transfer_conflict_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.active_transfer_conflict_prompt().cloned() else {
            return;
        };
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            if self.modal_inputs.conflict_rename_expanded {
                self.modal_inputs.conflict_rename_expanded = false;
                self.modal_inputs.conflict_rename_error = None;
                window.focus(&self.modal_focus, cx);
                cx.notify();
            } else {
                self.defer_transfer_conflict(prompt.request_id, window, cx);
            }
        } else if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.submit_transfer_rename(self.modal_inputs.conflict_apply_to_all, window, cx);
        } else if keystroke.key == "r"
            && !keystroke.modifiers.modified()
            && !self.modal_inputs.conflict_rename_expanded
        {
            cx.stop_propagation();
            self.modal_inputs.conflict_rename_expanded = true;
            cx.notify();
        }
    }
    pub(crate) fn accept_host_key(
        &mut self,
        request_id: TrustRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.send_command(
            AppCommand::AcceptHostKey(HostKeyDecisionCommand { request_id }),
            cx,
        ) {
            return;
        }
        let target_tab_id = self
            .state
            .modals
            .active
            .iter()
            .find_map(|modal| match modal {
                ModalRequest::HostKey(prompt) if prompt.request_id == request_id => {
                    Some(prompt.tab_id)
                }
                _ => None,
            });
        self.remove_modal(request_id);
        // Handshake continues; show Connecting until TabConnected lands.
        if let Some(tab_id) = target_tab_id
            && let Some(remote) = self
                .state
                .find_tab_mut(tab_id)
                .and_then(|tab| tab.remote_mut())
            && let ConnectionState::AwaitingHostKey {
                session_id,
                session_epoch,
                request_id: pending_request,
            } = remote.connection
            && pending_request == request_id
        {
            remote.connection = ConnectionState::Connecting {
                session_id,
                session_epoch,
            };
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }
    pub(crate) fn reject_host_key(
        &mut self,
        request_id: TrustRequestId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.send_command(AppCommand::RejectHostKey { request_id }, cx) {
            return;
        }
        let target_tab_id = self
            .state
            .modals
            .active
            .iter()
            .find_map(|modal| match modal {
                ModalRequest::HostKey(prompt) if prompt.request_id == request_id => {
                    Some(prompt.tab_id)
                }
                _ => None,
            });
        self.remove_modal(request_id);
        // The user declined — reflect it immediately. The actor's own
        // TabDisconnected for this session is dropped by the guard once
        // the state no longer matches, which is fine: same outcome.
        if let Some(tab_id) = target_tab_id
            && let Some(tab) = self.state.find_tab_mut(tab_id)
            && tab.remote().is_some_and(|remote| {
                matches!(
                    remote.connection,
                    ConnectionState::AwaitingHostKey {
                        request_id: pending_request,
                        ..
                    } if pending_request == request_id
                )
            })
        {
            tab.disconnect(DisconnectReason::UserRequested);
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }
    pub(crate) fn cancel_active_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(top) = self.top_overlay(cx) else {
            return;
        };
        match top {
            OverlayKind::CommandPalette => self.close_command_palette(window, cx),
            OverlayKind::TabSwitcher => self.close_tab_switcher(window, cx),
            OverlayKind::GoToPath => self.close_go_to_path(window, cx),
            OverlayKind::About => self.close_about(window, cx),
            OverlayKind::ProfileDeleteConfirm => self.cancel_delete_profile(window, cx),
            OverlayKind::SettingsSurface => {
                let compact = window.viewport_size().width
                    < px(crate::workspace::settings_render::COMPACT_SETTINGS_MAX_WIDTH);
                if compact
                    && self.settings.section == SettingsSection::Profiles
                    && self.settings.servers_detail_open
                {
                    self.close_servers_detail(cx);
                } else {
                    self.leave_settings(window, cx);
                }
            }
            OverlayKind::EditConflict => {
                if let Some(id) = self.active_edit_conflict_session(cx) {
                    self.resolve_edit_conflict(
                        id,
                        crate::workspace::remote_edit::ConflictChoice::Later,
                        cx,
                    );
                    self.restore_focus_after_modal(window, cx);
                }
            }
            OverlayKind::DeleteConfirm => self.cancel_delete_confirm(window, cx),
            OverlayKind::ChmodModal => self.cancel_chmod_modal(window, cx),
            OverlayKind::DirectorySearchModal => self.cancel_directory_search_modal(window, cx),
            OverlayKind::InlineEdit => {
                self.cancel_inline_edit(cx);
                self.restore_focus_after_modal(window, cx);
            }
            OverlayKind::LargeEditConfirm => {
                self.cancel_large_edit(cx);
                self.restore_focus_after_modal(window, cx);
            }
            OverlayKind::LargeCompareConfirm => {
                self.cancel_large_compare(cx);
                self.restore_focus_after_modal(window, cx);
            }
            OverlayKind::LargePreviewConfirm => {
                self.cancel_large_preview(cx);
                self.restore_focus_after_modal(window, cx);
            }
            OverlayKind::ConnectTailscalePicker => {
                if let Some(form) = &mut self.connect_form_ui.form {
                    form.tailscale_picker_open = false;
                }
                self.restore_focus_after_modal(window, cx);
                cx.notify();
            }
            OverlayKind::ConnectProfilePicker => {
                if let Some(form) = &mut self.connect_form_ui.form {
                    form.close_profile_picker();
                }
                self.restore_focus_after_modal(window, cx);
                cx.notify();
            }
            OverlayKind::ConnectForm => self.close_connect_form(window, cx),
            OverlayKind::KeyboardInteractive => {
                if let Some(prompt) = self.active_keyboard_interactive_prompt() {
                    let request_id = prompt.request_id;
                    self.cancel_keyboard_interactive(request_id, window, cx);
                }
            }
            OverlayKind::HostKeyTrust => {
                if let Some(prompt) = self.active_host_key_prompt() {
                    let request_id = prompt.request_id;
                    self.reject_host_key(request_id, window, cx);
                }
            }
            OverlayKind::TransferConflict => {
                if self.modal_inputs.conflict_rename_expanded {
                    self.modal_inputs.conflict_rename_expanded = false;
                    self.modal_inputs.conflict_rename_error = None;
                    window.focus(&self.modal_focus, cx);
                    cx.notify();
                } else if let Some(prompt) = self.active_transfer_conflict_prompt().cloned() {
                    self.defer_transfer_conflict(prompt.request_id, window, cx);
                }
            }
        }
    }

    pub(crate) fn open_go_to_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.any_overlay_blocking(OverlayKind::blocks_go_to_path, cx) {
            return;
        }
        let target_slot = self.state.focused_slot;
        let Some(tab) = self.active_tab(target_slot) else {
            return;
        };
        let target_tab_id = tab.id;
        let current = match &tab.target {
            PaneTarget::Empty => {
                self.show_status("Open a folder or connect to a server first.".into(), cx);
                return;
            }
            PaneTarget::Local(local) => local.path.as_ref().map(|path| path.as_str().to_string()),
            PaneTarget::Remote(remote) => remote
                .pane
                .path
                .as_ref()
                .map(|path| path.as_str().to_string()),
        };
        self.modal_inputs.about_open = false;
        self.text_inputs.remove(&TextInputTarget::GoToPath);
        self.go_to_path.open = true;
        self.go_to_path.target_tab_id = Some(target_tab_id);
        self.go_to_path.target_slot = Some(target_slot);
        match current {
            Some(current) => {
                self.go_to_path.input.set_value(current);
                self.go_to_path.select_on_first_render = true;
            }
            None => {
                self.go_to_path.input.clear();
                self.go_to_path.select_on_first_render = false;
            }
        }
        self.go_to_path.error = None;
        window.focus(&self.modal_focus, cx);
        cx.notify();
    }

    pub(crate) fn close_go_to_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to_path.open = false;
        self.go_to_path.target_tab_id = None;
        self.go_to_path.target_slot = None;
        self.go_to_path.input.clear();
        self.go_to_path.error = None;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    /// Dismiss About and restore keyboard-usable focus.
    pub(crate) fn close_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.modal_inputs.about_open {
            return;
        }
        self.modal_inputs.about_open = false;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn submit_go_to_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.go_to_path.input.value().trim().to_string();
        if raw.is_empty() {
            self.go_to_path.error = Some("Enter a full folder path.".into());
            cx.notify();
            return;
        }
        let Some(target_tab_id) = self.go_to_path.target_tab_id else {
            self.close_go_to_path(window, cx);
            return;
        };
        let Some(target_side) = self
            .state
            .find_tab(target_tab_id)
            .and_then(|tab| tab.fs_side())
        else {
            self.go_to_path.open = false;
            self.go_to_path.target_tab_id = None;
            self.go_to_path.target_slot = None;
            self.go_to_path.input.clear();
            self.go_to_path.error = None;
            self.show_status("The target tab was closed.".into(), cx);
            self.restore_focus_after_modal(window, cx);
            cx.notify();
            return;
        };

        match target_side {
            macsftp_core::FsSide::Local => {
                let expanded = expand_home(&raw);
                let path = LocalPath::new(expanded);
                let fs_path = Path::new(path.as_str());
                if !fs_path.is_dir() {
                    let message = if fs_path.exists() {
                        "This location isn’t a folder."
                    } else {
                        "This location wasn’t found."
                    };
                    self.go_to_path.error = Some(message.into());
                    self.show_status(message.into(), cx);
                    cx.notify();
                    return;
                }
                self.go_to_path.open = false;
                self.go_to_path.target_tab_id = None;
                self.go_to_path.target_slot = None;
                self.go_to_path.input.clear();
                self.go_to_path.error = None;
                self.navigate_tab_local(target_tab_id, path, HistoryOp::Push, window, cx);
            }
            macsftp_core::FsSide::Remote => {
                self.go_to_path.open = false;
                self.go_to_path.target_tab_id = None;
                self.go_to_path.target_slot = None;
                self.go_to_path.input.clear();
                self.go_to_path.error = None;
                self.navigate_tab_remote(target_tab_id, RemotePath::new(raw), HistoryOp::Push, cx);
            }
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn handle_go_to_path_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.go_to_path.open {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.submit_go_to_path(window, cx);
        }
    }

    pub(crate) fn render_go_to_path_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample("go-to-path", self.go_to_path.open, window, cx);
        if !self.go_to_path.open {
            return None;
        }
        let theme = cx.theme().clone();
        let side_label = match self
            .go_to_path
            .target_tab_id
            .and_then(|tab_id| self.state.find_tab(tab_id))
            .and_then(|tab| tab.fs_side())
        {
            Some(macsftp_core::FsSide::Local) => "My Mac",
            Some(macsftp_core::FsSide::Remote) => "Server",
            None => "Folder",
        };

        let card = native_modal_card(&theme, 340.0)
            .gap(px(14.0))
            .key_context("GoToPath")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(Self::handle_go_to_path_key))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        icon(IconName::Folder, theme.colors.text_muted)
                            .w(px(32.0))
                            .h(px(32.0)),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .truncate()
                            .text_role(&theme, theme.typography.title)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.colors.text)
                            .child(format!("Go to Folder ({side_label})")),
                    ),
            )
            .child(self.render_text_input(TextInputTarget::GoToPath, "go-to-path-input", cx))
            .when_some(self.go_to_path.error.clone(), |card, error| {
                card.child(
                    div()
                        .text_center()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.error)
                        .child(error),
                )
            })
            .child(
                div()
                    .mt(px(4.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        native_modal_button(
                            "go-to-path-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.close_go_to_path(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "go-to-path-go",
                            "Go",
                            NativeModalButtonRole::Primary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.submit_go_to_path(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            modal_scrim("go-to-path-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }
    pub(crate) fn render_connect_form_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let fade = OverlayFade::sample(
            "connect-form",
            self.connect_form_ui.form.is_some(),
            window,
            cx,
        );
        let form = self.connect_form_ui.form.as_ref()?;
        let theme = cx.theme().clone();

        let connect_input_box = |field: ConnectField,
                                 state: &InputState,
                                 placeholder: &'static str,
                                 secret: Option<bool>,
                                 cx: &mut Context<Self>| {
            let masked = secret.is_some_and(|revealed| !revealed);
            let input_el = if secret.is_some() {
                text_field(
                    ("connect-input", field as usize),
                    TextFieldModel {
                        state,
                        placeholder,
                        focused: form.focused_field == field,
                        masked,
                    },
                    cx,
                )
                .into_any_element()
            } else if let Some(binding) = form.inputs.get(&field) {
                plain_text_field(("connect-input", field as usize), binding, cx).into_any_element()
            } else {
                div().into_any_element()
            };
            div()
                .id(("connect-field", field as usize))
                .flex_1()
                .min_w_0()
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    if let Some(form) = &mut workspace.connect_form_ui.form {
                        form.focused_field = field;
                        if let Some(input) = form.inputs.get(&field) {
                            input.focus(window, cx);
                        } else {
                            window.focus(&workspace.connect_form_ui.focus, cx);
                        }
                        cx.notify();
                    }
                }))
                .child(input_el)
        };

        // `secret` is Some for secret fields: the value renders as characters
        // while the toggle is on, and a trailing Show/Hide button flips it.
        let field_row = |label: &'static str,
                         field: ConnectField,
                         state: &InputState,
                         placeholder: &'static str,
                         secret: Option<bool>,
                         cx: &mut Context<Self>| {
            let revealed = secret.unwrap_or(false);
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(96.0))
                        .flex_none()
                        .text_role(&theme, theme.typography.label)
                        .text_color(theme.colors.text_muted)
                        .child(label),
                )
                .child(connect_input_box(field, state, placeholder, secret, cx));
            if secret.is_some() {
                row = row.child(
                    icon_button(
                        ("connect-reveal", field as usize),
                        if revealed {
                            IconName::EyeOff
                        } else {
                            IconName::Eye
                        },
                        if revealed { "Hide" } else { "Show" },
                    )
                    .on_click(cx.listener(
                        move |workspace, _event, window, cx| {
                            if let Some(form) = &mut workspace.connect_form_ui.form {
                                match field {
                                    ConnectField::Password => {
                                        form.show_password = !form.show_password
                                    }
                                    ConnectField::Passphrase => {
                                        form.show_passphrase = !form.show_passphrase;
                                    }
                                    _ => {}
                                }
                                if form.focused_field == field
                                    && let Some(input) = form.inputs.get(&field)
                                {
                                    input.focus(window, cx);
                                }
                                cx.notify();
                            }
                        },
                    )),
                );
            }
            row
        };

        let max_connect_height = (window.viewport_size().height - px(32.0)).max(px(240.0));
        let mut card = div()
            .id("connect-form-card")
            .flex()
            .flex_col()
            .w_full()
            .p(px(16.0))
            .gap(px(12.0))
            .max_h(max_connect_height)
            .overflow_y_scroll()
            .scrollbar_width(px(0.0))
            .track_scroll(&self.connect_form_ui.scroll)
            .child(modal_title(&theme, "Connect to Server"));

        if let Some(error) = &form.error {
            card = card.child(
                div()
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.error)
                    .child(error.clone()),
            );
        }

        let profiles = cx.resources().profiles.profiles().to_vec();
        let trigger_label = form.profile_trigger_label(&profiles);
        let profile_picker_open = form.profile_picker_open;
        let selected_profile_id = form.source_profile_id;

        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(96.0))
                        .flex_none()
                        .text_role(&theme, theme.typography.label)
                        .text_color(theme.colors.text_muted)
                        .child("Server"),
                )
                .child(
                    div()
                        .id("profile-picker-trigger")
                        .debug_selector(|| "profile-picker-trigger".to_string())
                        .flex_1()
                        .min_w_0()
                        .h(px(28.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .bg(theme.input_background(false))
                        .border_1()
                        .border_color(if profile_picker_open {
                            theme.colors.border_focused
                        } else {
                            theme.colors.border
                        })
                        .rounded(theme.sizes.input_radius)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.colors.element_hover))
                        .on_click(cx.listener(|workspace, _event, _window, cx| {
                            if let Some(form) = &mut workspace.connect_form_ui.form {
                                form.profile_picker_open = !form.profile_picker_open;
                                if form.profile_picker_open {
                                    form.ssh_config_picker_open = false;
                                    form.tailscale_picker_open = false;
                                    workspace.refresh_tailnet_hosts(cx);
                                }
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_role(&theme, theme.typography.body)
                                .text_color(theme.colors.text)
                                .child(trigger_label),
                        )
                        .child(icon(
                            IconName::ChevronDown,
                            if profile_picker_open {
                                theme.colors.accent
                            } else {
                                theme.colors.text_muted
                            },
                        )),
                )
                .child(
                    text_button("connect-manage-profiles", "Manage Servers…").on_click(
                        cx.listener(|workspace, _event, window, cx| {
                            // OpenProfiles is gated on connect_form being closed;
                            // dismiss Connect first so Settings Profiles can open.
                            workspace.close_connect_form(window, cx);
                            workspace.modal_inputs.about_open = false;
                            workspace.surface = WorkspaceSurface::Settings;
                            workspace.set_settings_section(SettingsSection::Profiles, cx);
                            workspace.workspace_focus.focus(window, cx);
                            cx.notify();
                        }),
                    ),
                ),
        );

        if profile_picker_open {
            let filtered = self.filtered_connect_profiles(cx);

            let mut list_items = div().flex().flex_col().gap(px(4.0)).p(px(4.0));
            if profiles.is_empty() {
                list_items = list_items.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("No servers. Add one in Settings."),
                );
            } else if filtered.is_empty() {
                list_items = list_items.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("No matching items"),
                );
            } else {
                list_items = list_items.children(filtered.into_iter().map(|profile| {
                    let profile_id = profile.id;
                    let is_selected = selected_profile_id == Some(profile_id);
                    let label = profile_list_label(profile, self.settings.tailnet.hosts.as_ref());
                    div()
                        .id(("profile-picker-row", profile.id.0))
                        .px(px(12.0))
                        .py(px(6.0))
                        .min_w_0()
                        .truncate()
                        .border_l_2()
                        .border_color(if is_selected {
                            theme.colors.accent
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .rounded(theme.sizes.button_radius)
                        .bg(if is_selected {
                            theme.colors.element_selected
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .cursor_pointer()
                        .text_role(
                            &theme,
                            if is_selected {
                                theme.typography.body_medium
                            } else {
                                theme.typography.body
                            },
                        )
                        .text_color(theme.colors.text)
                        .when(!is_selected, |row| {
                            row.hover(|style| style.bg(theme.colors.element_hover))
                        })
                        .on_click(cx.listener(move |workspace, _event, _window, cx| {
                            workspace.select_connect_profile(profile_id, cx);
                        }))
                        .child(label)
                }));
            }

            let is_manual = selected_profile_id.is_none();
            let picker_content = div()
                .flex()
                .flex_col()
                .gap_0()
                .child(
                    div()
                        .id("profile-picker-filter")
                        .p(px(6.0))
                        .border_b_1()
                        .border_color(theme.colors.border)
                        .child(plain_text_field(
                            "profile-picker-filter-input",
                            form.inputs
                                .get(&ConnectField::ProfileFilter)
                                .expect("open picker must prepare its filter input"),
                            cx,
                        )),
                )
                .child(list_items)
                .child(
                    div()
                        .border_t_1()
                        .border_color(theme.colors.border)
                        .p(px(4.0))
                        .child(
                            div()
                                .id("profile-picker-manual-entry")
                                .px(px(12.0))
                                .py(px(6.0))
                                .min_w_0()
                                .border_l_2()
                                .border_color(if is_manual {
                                    theme.colors.accent
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .rounded(theme.sizes.button_radius)
                                .bg(if is_manual {
                                    theme.colors.element_selected
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .cursor_pointer()
                                .text_role(
                                    &theme,
                                    if is_manual {
                                        theme.typography.body_medium
                                    } else {
                                        theme.typography.body
                                    },
                                )
                                .text_color(if is_manual {
                                    theme.colors.text
                                } else {
                                    theme.colors.text_muted
                                })
                                .when(!is_manual, |row| {
                                    row.hover(|style| style.bg(theme.colors.element_hover))
                                })
                                .on_click(cx.listener(|workspace, _event, _window, cx| {
                                    if let Some(form) = &mut workspace.connect_form_ui.form {
                                        form.switch_to_manual_entry();
                                        cx.notify();
                                    }
                                }))
                                .child("Enter Details"),
                        ),
                );
            let picker_panel = div()
                .id("profile-picker-panel")
                // Start under the field column: 96px label width + 8px gap.
                .ml(px(96.0 + 8.0))
                .max_h(px(200.0))
                .relative()
                .border_1()
                .border_color(theme.colors.border)
                .rounded(theme.sizes.input_radius)
                .bg(theme.colors.elevated_surface)
                .child(
                    div()
                        .id("profile-picker-scroll")
                        .max_h(px(200.0))
                        .overflow_y_scroll()
                        .scrollbar_width(px(0.0))
                        .track_scroll(self.profile_picker_scroll())
                        .child(picker_content),
                )
                .child(macsftp_ui::Scrollbar::vertical(
                    "profile-picker-scrollbar",
                    self.profile_picker_scroll().clone(),
                    self.profile_picker_scrollbar(),
                    window,
                    cx,
                ));
            card = card.child(picker_panel);
        }

        let ssh_config_picker_open = form.ssh_config_picker_open;
        let ssh_config_loading = form.ssh_config.loading;
        let ssh_config_error = form.ssh_config.error.clone();
        let ssh_config_entries = form.ssh_config.entries.clone();
        card =
            card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_none()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("SSH Config"),
                    )
                    .child(
                        div()
                            .id("ssh-config-picker-trigger")
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .border_1()
                            .border_color(theme.colors.border)
                            .rounded(theme.sizes.input_radius)
                            .cursor_pointer()
                            .on_click(cx.listener(|workspace, _event, _window, cx| {
                                workspace.toggle_connect_ssh_config_picker(cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_role(&theme, theme.typography.body)
                                    .text_color(theme.colors.text)
                                    .child("Prefill from ~/.ssh/config…"),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_role(&theme, theme.typography.label)
                                    .text_color(theme.colors.text_muted)
                                    .child(if ssh_config_picker_open { "▴" } else { "▾" }),
                            ),
                    )
                    .child(text_button("connect-reload-ssh-config", "Reload").on_click(
                        cx.listener(|workspace, _event, _window, cx| {
                            if let Some(form) = &mut workspace.connect_form_ui.form {
                                form.ssh_config_picker_open = true;
                                form.profile_picker_open = false;
                                form.tailscale_picker_open = false;
                            }
                            workspace.load_connect_ssh_config(cx);
                        }),
                    )),
            );

        if ssh_config_picker_open {
            let mut ssh_picker_content = div().flex().flex_col().gap_0();
            if ssh_config_loading {
                ssh_picker_content = ssh_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("Reading ~/.ssh/config…"),
                );
            } else if let Some(error) = ssh_config_error {
                ssh_picker_content = ssh_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.error)
                        .child(error),
                );
            } else if ssh_config_entries.is_empty() {
                ssh_picker_content = ssh_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("No hosts found in ~/.ssh/config."),
                );
            } else {
                ssh_picker_content =
                    ssh_picker_content.children(ssh_config_entries.into_iter().enumerate().map(
                        |(index, entry)| {
                            let alias = entry.alias.clone();
                            let detail = entry.endpoint_label();
                            div()
                                .id(("ssh-config-picker-row", index))
                                .px_2()
                                .py_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .rounded(theme.sizes.button_radius)
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.colors.element_hover))
                                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                                    workspace.select_connect_ssh_config_host(&alias, cx);
                                }))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_role(&theme, theme.typography.body)
                                        .text_color(theme.colors.text)
                                        .child(entry.alias),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .max_w(px(180.0))
                                        .truncate()
                                        .text_role(&theme, theme.typography.secondary)
                                        .text_color(theme.colors.text_muted)
                                        .child(detail),
                                )
                        },
                    ));
            }
            let ssh_picker_panel = div()
                .id("ssh-config-picker-panel")
                .ml(px(96.0 + 6.5))
                .max_h(px(180.0))
                .relative()
                .border_1()
                .border_color(theme.colors.border)
                .rounded(theme.sizes.input_radius)
                .bg(theme.colors.surface)
                .child(
                    div()
                        .id("ssh-config-picker-scroll")
                        .max_h(px(180.0))
                        .overflow_y_scroll()
                        .scrollbar_width(px(0.0))
                        .track_scroll(&self.connect_form_ui.ssh_config_picker_scroll)
                        .child(ssh_picker_content),
                )
                .child(macsftp_ui::Scrollbar::vertical(
                    "ssh-config-picker-scrollbar",
                    self.connect_form_ui.ssh_config_picker_scroll.clone(),
                    &self.connect_form_ui.ssh_config_picker_scrollbar,
                    window,
                    cx,
                ));
            card = card.child(ssh_picker_panel);
        }

        let tailscale_picker_open = form.tailscale_picker_open;
        let tailscale_loading = form.tailscale.loading;
        let tailscale_error = form.tailscale.error.clone();
        let tailscale_entries = form.tailscale.entries.clone();
        let tailscale_selected_index = form.tailscale.selected_index;
        let tailscale_trigger_focus = self.connect_form_ui.tailscale_picker_trigger_focus.clone();
        let tailscale_rows_focus = self.connect_form_ui.tailscale_picker_rows_focus.clone();
        let tailscale_trigger_focused = tailscale_trigger_focus.is_focused(window);
        card =
            card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_none()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Tailscale"),
                    )
                    .child(
                        div()
                            .id("tailscale-picker-trigger")
                            .debug_selector(|| "tailscale-picker-trigger".to_string())
                            .aria_label("Choose a Tailscale device")
                            .track_focus(&tailscale_trigger_focus)
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .border_1()
                            .border_color(if tailscale_picker_open || tailscale_trigger_focused {
                                theme.colors.border_focused
                            } else {
                                theme.colors.border
                            })
                            .rounded(theme.sizes.input_radius)
                            .cursor_pointer()
                            .on_mouse_down(gpui_kit::MouseButton::Left, {
                                let focus = tailscale_trigger_focus.clone();
                                move |_, window, cx| {
                                    window.focus(&focus, cx);
                                }
                            })
                            .on_click(cx.listener(|workspace, _event, window, cx| {
                                workspace.toggle_connect_tailscale_picker(window, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_role(&theme, theme.typography.body)
                                    .text_color(theme.colors.text)
                                    .child("Choose a Tailscale device…"),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_role(&theme, theme.typography.label)
                                    .text_color(theme.colors.text_muted)
                                    .child(if tailscale_picker_open { "▴" } else { "▾" }),
                            ),
                    )
                    .child(text_button("connect-reload-tailscale", "Reload").on_click(
                        cx.listener(|workspace, _event, _window, cx| {
                            if let Some(form) = &mut workspace.connect_form_ui.form {
                                form.tailscale_picker_open = true;
                                form.profile_picker_open = false;
                                form.ssh_config_picker_open = false;
                            }
                            workspace.load_connect_tailscale_nodes(cx);
                        }),
                    )),
            );

        if tailscale_picker_open {
            let mut tailscale_picker_content = div().flex().flex_col().gap_0();
            if tailscale_loading {
                tailscale_picker_content = tailscale_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("Reading Tailscale status…"),
                );
            } else if let Some(error) = tailscale_error {
                tailscale_picker_content = tailscale_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.error)
                        .child(error),
                );
            } else if tailscale_entries.is_empty() {
                tailscale_picker_content = tailscale_picker_content.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.text_muted)
                        .child("No online Tailscale devices found."),
                );
            } else {
                tailscale_picker_content =
                    tailscale_picker_content
                        .track_focus(&tailscale_rows_focus)
                        .children(tailscale_entries.into_iter().enumerate().map(
                            |(index, node)| {
                                let address = node.address.clone();
                                let selected = index == tailscale_selected_index;
                                div()
                                    .id(("tailscale-picker-row", index))
                                    .debug_selector(move || format!("tailscale-picker-row-{index}"))
                                    .px_2()
                                    .py_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .rounded(theme.sizes.button_radius)
                                    .bg(if selected {
                                        theme.colors.element_selected
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .cursor_pointer()
                                    .hover(|style| style.bg(theme.colors.element_hover))
                                    .on_click(cx.listener(move |workspace, _event, window, cx| {
                                        workspace
                                            .select_connect_tailscale_host(&address, window, cx);
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_role(&theme, theme.typography.body)
                                            .text_color(theme.colors.text)
                                            .child(node.host_name),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .max_w(px(180.0))
                                            .truncate()
                                            .text_role(&theme, theme.typography.secondary)
                                            .text_color(theme.colors.text_muted)
                                            .child(node.address),
                                    )
                            },
                        ));
            }
            let tailscale_picker_panel = div()
                .id("tailscale-picker-panel")
                .ml(px(96.0 + 6.5))
                .max_h(px(180.0))
                .relative()
                .border_1()
                .border_color(theme.colors.border)
                .rounded(theme.sizes.input_radius)
                .bg(theme.colors.surface)
                .child(
                    div()
                        .id("tailscale-picker-scroll")
                        .max_h(px(180.0))
                        .overflow_y_scroll()
                        .scrollbar_width(px(0.0))
                        .track_scroll(&self.connect_form_ui.tailscale_picker_scroll)
                        .child(tailscale_picker_content),
                )
                .child(macsftp_ui::Scrollbar::vertical(
                    "tailscale-picker-scrollbar",
                    self.connect_form_ui.tailscale_picker_scroll.clone(),
                    &self.connect_form_ui.tailscale_picker_scrollbar,
                    window,
                    cx,
                ));
            card = card.child(tailscale_picker_panel);
        }

        // When prefilled from a saved profile, `use_profile` restores the
        // secret from the Keychain into the form, so the field is usually
        // already filled. If the Keychain entry is missing, the field is
        // blank and the user re-enters it.
        if form.source_profile_id.is_some() {
            card = card.child(
                div()
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.text_muted)
                    .child("Saved sign-in details are loaded from your Mac’s Keychain."),
            );
        }

        let auth_segment = |label: &'static str,
                            method: AuthMethodKind,
                            id: &'static str,
                            cx: &mut Context<Self>| {
            let selected = form.auth_method == method;
            Button::new(id)
                .px_2()
                .py_1()
                .rounded(px(5.0))
                .border_1()
                .border_color(if selected {
                    theme.colors.border
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if selected {
                    theme.colors.elevated_surface
                } else {
                    gpui_kit::transparent_black()
                })
                .whitespace_nowrap()
                .text_role(
                    &theme,
                    if selected {
                        theme.typography.body_medium
                    } else {
                        theme.typography.secondary
                    },
                )
                .text_color(if selected {
                    theme.colors.text
                } else {
                    theme.colors.text_muted
                })
                .when(!selected, |btn| {
                    btn.hover(|style| style.text_color(theme.colors.text))
                })
                .focus_visible(|style| style.border_color(theme.colors.border_focused))
                .accessibility_label(label)
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    if let Some(form) = &mut workspace.connect_form_ui.form {
                        form.set_auth_method(method);
                        cx.notify();
                    }
                    workspace.focus_connect_field(window, cx);
                }))
                .child(label)
        };

        if let Some(route) = form.route_display(&profiles) {
            let mut route_block = div()
                .id("connect-route")
                .debug_selector(|| "connect-route".to_string())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(96.0))
                                .flex_none()
                                .text_role(&theme, theme.typography.label)
                                .text_color(theme.colors.text_muted)
                                .child("Route"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_role(&theme, theme.typography.body)
                                .text_color(theme.colors.text)
                                .child(route.label),
                        ),
                );
            if let Some(detail) = route.detail {
                route_block = route_block.child(
                    div()
                        .pl(px(104.0))
                        .text_role(&theme, theme.typography.mono)
                        .text_color(theme.colors.text_muted)
                        .child(detail),
                );
            }
            if route.proxy_warning {
                route_block = route_block.child(
                    div()
                        .id("connect-proxy-warning")
                        .debug_selector(|| "connect-proxy-warning".to_string())
                        .pl(px(104.0))
                        .text_role(&theme, theme.typography.secondary)
                        .text_color(theme.colors.warning)
                        .child("This command runs on this Mac. Do not put a password in it."),
                );
            }
            card = card.child(route_block);
        }

        card = card
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_none()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Server & Port"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(connect_input_box(
                                ConnectField::Host,
                                &form.host,
                                ConnectField::Host.placeholder(),
                                None,
                                cx,
                            ))
                            .child(
                                div()
                                    .w(px(68.0))
                                    .flex_none()
                                    .flex()
                                    .child(connect_input_box(
                                        ConnectField::Port,
                                        &form.port,
                                        ConnectField::Port.placeholder(),
                                        None,
                                        cx,
                                    )),
                            ),
                    ),
            )
            .child(field_row(
                "Username",
                ConnectField::Username,
                &form.username,
                ConnectField::Username.placeholder(),
                None,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(96.0))
                            .flex_none()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Sign-In Method"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .p_0p5()
                            .rounded(px(7.0))
                            .bg(theme.colors.element_active)
                            .border_1()
                            .border_color(theme.colors.border)
                            .child(auth_segment(
                                "Password",
                                AuthMethodKind::Password,
                                "auth-password",
                                cx,
                            ))
                            .child(auth_segment(
                                "Key File",
                                AuthMethodKind::PrivateKey,
                                "auth-private-key",
                                cx,
                            ))
                            .child(auth_segment(
                                "Server Prompts",
                                AuthMethodKind::KeyboardInteractive,
                                "auth-keyboard-interactive",
                                cx,
                            ))
                            .child(auth_segment(
                                "SSH Agent",
                                AuthMethodKind::SshAgent,
                                "auth-agent",
                                cx,
                            )),
                    ),
            );

        card = match form.auth_method {
            AuthMethodKind::Password => card.child(field_row(
                "Password",
                ConnectField::Password,
                form.password.as_input_state(),
                ConnectField::Password.placeholder(),
                Some(form.show_password),
                cx,
            )),
            AuthMethodKind::PrivateKey => card
                .child(field_row(
                    "Key File Path",
                    ConnectField::KeyPath,
                    &form.key_path,
                    ConnectField::KeyPath.placeholder(),
                    None,
                    cx,
                ))
                .child(field_row(
                    "Key Password",
                    ConnectField::Passphrase,
                    form.passphrase.as_input_state(),
                    ConnectField::Passphrase.placeholder(),
                    Some(form.show_passphrase),
                    cx,
                )),
            AuthMethodKind::KeyboardInteractive => card,
            AuthMethodKind::SshAgent => card.child(field_row(
                "Agent Location",
                ConnectField::AgentSocket,
                &form.agent_socket,
                ConnectField::AgentSocket.placeholder(),
                None,
                cx,
            )),
        };

        card = card.child(
            modal_action_row(&theme)
                .child(
                    text_button("connect-cancel", "Cancel").on_click(cx.listener(
                        |workspace, _event, window, cx| {
                            workspace.close_connect_form(window, cx);
                        },
                    )),
                )
                .child(
                    text_button("connect-submit", "Connect")
                        .primary(true)
                        .on_click(cx.listener(|workspace, _event, window, cx| {
                            workspace.submit_connect_form(window, cx);
                        })),
                ),
        );

        let connect_shell = modal_card(&theme, 480.0)
            .relative()
            .p(px(0.0))
            .gap(px(0.0))
            .max_h(max_connect_height)
            .overflow_hidden()
            .key_context(crate::app_actions::CONNECT_FORM_CONTEXT)
            .on_action(cx.listener(
                |workspace, _: &crate::app_actions::FocusNextField, window, cx| {
                    workspace.cycle_connect_focus(false, window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace, _: &crate::app_actions::FocusPreviousField, window, cx| {
                    workspace.cycle_connect_focus(true, window, cx);
                },
            ))
            .track_focus(&self.connect_form_ui.focus)
            .on_key_down(cx.listener(Self::handle_connect_form_key))
            .child(card)
            .child(macsftp_ui::Scrollbar::vertical(
                "connect-form-scrollbar",
                self.connect_form_ui.scroll.clone(),
                &self.connect_form_ui.scrollbar,
                window,
                cx,
            ));

        Some(
            modal_scrim("connect-form-scrim", &theme, fade.opacity())
                .child(connect_shell)
                .into_any_element(),
        )
    }

    pub(crate) fn handle_keyboard_interactive_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.active_keyboard_interactive_prompt() else {
            return;
        };
        let request_id = prompt.request_id;
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" {
            self.cancel_keyboard_interactive(request_id, window, cx);
            cx.stop_propagation();
            return;
        }
        if keystroke.key == "enter" {
            self.submit_keyboard_interactive(request_id, window, cx);
            cx.stop_propagation();
            return;
        }
        let Some(inputs) = self.modal_inputs.keyboard_interactive.get_mut(&request_id) else {
            return;
        };
        if keystroke.key == "tab" && !inputs.inputs.is_empty() {
            let delta: isize = if keystroke.modifiers.shift { -1 } else { 1 };
            inputs.focused_index = (inputs.focused_index as isize + delta)
                .rem_euclid(inputs.inputs.len() as isize)
                as usize;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if keystroke.modifiers.platform && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                && let Some(input) = inputs.inputs.get_mut(inputs.focused_index)
            {
                input.state_mut().insert(&text);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if let Some(input) = inputs.inputs.get_mut(inputs.focused_index)
            && input.state_mut().handle_keystroke(keystroke) == InputKeyResult::Handled
        {
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(crate) fn render_keyboard_interactive_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.active_keyboard_interactive_prompt().is_some();
        let fade = OverlayFade::sample("keyboard-interactive", open, window, cx);
        let prompt = self.active_keyboard_interactive_prompt()?.clone();
        let inputs = self
            .modal_inputs
            .keyboard_interactive
            .get(&prompt.request_id)?;
        let theme = cx.theme().clone();
        let request_id = prompt.request_id;
        let target_label = self.modal_target_context(prompt.scope.tab_id);
        let mut card = native_modal_card(&theme, 380.0)
            .gap(px(14.0))
            .id("keyboard-interactive-card")
            .key_context("KeyboardInteractive")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(Self::handle_keyboard_interactive_key))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        icon(IconName::Server, theme.colors.text_muted)
                            .w(px(32.0))
                            .h(px(32.0)),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .w_full()
                            .text_center()
                            .truncate()
                            .text_role(&theme, theme.typography.title)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.colors.text)
                            .child(if prompt.name.is_empty() {
                                "Complete Sign-In".to_string()
                            } else {
                                prompt.name.clone()
                            }),
                    )
                    .when_some(target_label, |header, context| {
                        header.child(modal_secondary_text(&theme, context).text_center())
                    })
                    .when(!prompt.instruction.is_empty(), |header| {
                        header.child(
                            modal_secondary_text(&theme, prompt.instruction.clone()).text_center(),
                        )
                    }),
            );
        for (index, field) in prompt.prompts.iter().enumerate() {
            let input = inputs.inputs.get(index)?;
            card = card.child(
                div()
                    .id(("keyboard-interactive-field", index))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |workspace, _event, window, cx| {
                        if let Some(inputs) = workspace
                            .modal_inputs
                            .keyboard_interactive
                            .get_mut(&request_id)
                        {
                            inputs.focused_index = index;
                        }
                        window.focus(&workspace.modal_focus, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child(field.prompt.clone()),
                    )
                    .child(text_field(
                        ("keyboard-interactive-input", index),
                        TextFieldModel {
                            state: input.state(),
                            placeholder: "",
                            focused: inputs.focused_index == index,
                            masked: !field.echo,
                        },
                        cx,
                    )),
            );
        }
        card = card.child(
            div()
                .mt(px(6.0))
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    native_modal_button(
                        "keyboard-interactive-cancel",
                        "Cancel",
                        NativeModalButtonRole::Secondary,
                        &theme,
                    )
                    .flex_1()
                    .min_w_0()
                    .on_click(cx.listener(
                        move |workspace, _event, window, cx| {
                            workspace.cancel_keyboard_interactive(request_id, window, cx);
                        },
                    )),
                )
                .child(
                    native_modal_button(
                        "keyboard-interactive-submit",
                        "Continue",
                        NativeModalButtonRole::Primary,
                        &theme,
                    )
                    .flex_1()
                    .min_w_0()
                    .on_click(cx.listener(
                        move |workspace, _event, window, cx| {
                            workspace.submit_keyboard_interactive(request_id, window, cx);
                        },
                    )),
                ),
        );
        Some(
            modal_scrim("keyboard-interactive-scrim", &theme, fade.opacity())
                .debug_selector(|| "keyboard-interactive-scrim".into())
                .child(card)
                .into_any_element(),
        )
    }

    pub(crate) fn render_host_key_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.active_host_key_prompt().is_some();
        let fade = OverlayFade::sample("host-key", open, window, cx);
        let prompt = self.active_host_key_prompt()?.clone();
        let theme = cx.theme().clone();
        let request_id = prompt.request_id;

        let info_row = |label: &'static str, value: SharedString, mono: bool| {
            div()
                .flex()
                .gap_2()
                .child(
                    div()
                        .w(px(96.0))
                        .flex_none()
                        .text_role(&theme, theme.typography.label)
                        .text_color(theme.colors.text_muted)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_role(
                            &theme,
                            if mono {
                                theme.typography.mono
                            } else {
                                theme.typography.body
                            },
                        )
                        .text_color(theme.colors.text)
                        .child(value),
                )
        };

        let target_label = self.modal_target_context(prompt.tab_id);
        let card = native_modal_card(&theme, 400.0)
            .gap(px(14.0))
            .key_context("HostKeyModal")
            .track_focus(&self.modal_focus)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        icon(IconName::Server, theme.colors.text_muted)
                            .w(px(34.0))
                            .h(px(34.0)),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .w_full()
                            .text_center()
                            .truncate()
                            .text_role(&theme, theme.typography.title)
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.colors.text)
                            .child("Verify Server"),
                    )
                    .when_some(target_label, |header, context| {
                        header.child(modal_secondary_text(&theme, context).text_center())
                    })
                    .child(
                        modal_secondary_text(
                            &theme,
                            "Verify this server’s fingerprint before trusting it.",
                        )
                        .text_center(),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.colors.border)
                    .bg(theme.colors.surface)
                    .child(info_row(
                        "Server Address",
                        format!("{}:{}", prompt.host, prompt.port).into(),
                        false,
                    ))
                    .child(info_row("Key Type", prompt.algorithm.clone().into(), false))
                    .child(info_row(
                        "Fingerprint",
                        prompt.fingerprint_sha256.clone().into(),
                        true,
                    ))
                    .child(info_row(
                        "Save Location",
                        "~/Library/Application Support/macSFTP/known_hosts".into(),
                        true,
                    )),
            )
            .child(
                div()
                    .mt(px(4.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        native_modal_button(
                            "host-key-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            move |workspace, _event, window, cx| {
                                workspace.reject_host_key(request_id, window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "host-key-trust",
                            "Trust and Save",
                            NativeModalButtonRole::Primary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            move |workspace, _event, window, cx| {
                                workspace.accept_host_key(request_id, window, cx);
                            },
                        )),
                    ),
            );

        Some(
            modal_scrim("host-key-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }
    pub(crate) fn render_transfer_conflict_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.active_transfer_conflict_prompt().is_some();
        let fade = OverlayFade::sample("transfer-conflict", open, window, cx);
        let prompt = self.active_transfer_conflict_prompt()?.clone();
        let theme = cx.theme().clone();
        let apply_to_all = self.modal_inputs.conflict_apply_to_all;
        let rename_expanded = self.modal_inputs.conflict_rename_expanded;
        let source = match &prompt.source {
            TransferEndpoint::Local(path) => path.as_str().to_string(),
            TransferEndpoint::Remote(path) => path.as_str().to_string(),
        };
        let destination = match &prompt.destination {
            TransferEndpoint::Local(path) => path.as_str().to_string(),
            TransferEndpoint::Remote(path) => path.as_str().to_string(),
        };
        let dest_path = Path::new(&destination);
        let file_name = dest_path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&destination)
            .to_string();
        let dest_dir = dest_path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("/")
            .to_string();

        let middle_truncate = |value: &str, max_chars: usize| -> String {
            let count = value.chars().count();
            if count <= max_chars || max_chars < 10 {
                return value.to_string();
            }
            let tail_len = (max_chars - 1) * 2 / 3;
            let head_len = max_chars - 1 - tail_len;
            let head: String = value.chars().take(head_len).collect();
            let tail: String = value.chars().skip(count - tail_len).collect();
            format!("{head}…{tail}")
        };

        let comparison = conflict_comparison_summary(
            prompt.source_size,
            prompt.source_modified_at,
            prompt.destination_size,
            prompt.destination_modified_at,
        );
        let has_dest_details =
            prompt.destination_size.is_some() || prompt.destination_modified_at.is_some();
        let mut meta_parts = vec![format!("Already in {dest_dir}")];
        if !has_dest_details
            && (prompt.source_size.is_some() || prompt.source_modified_at.is_some())
        {
            meta_parts.push(comparison.incoming_line.clone());
        }
        let subtitle = meta_parts.join(" · ");

        let transfers = cx.transfers();
        let remaining_for_plan = transfers
            .pending_conflicts
            .iter()
            .filter(|conflict| conflict.plan_id == prompt.plan_id)
            .count();
        let is_single_file_transfer = transfers
            .find_plan(prompt.plan_id)
            .is_some_and(|plan| plan.planned_count <= 1 && plan.child_jobs.len() <= 1)
            && remaining_for_plan <= 1;
        let show_apply_to_all = !is_single_file_transfer;
        let apply_label = if remaining_for_plan > 1 {
            format!("Apply to all ({remaining_for_plan})")
        } else {
            "Apply to all".to_string()
        };

        let (
            card_bg,
            card_border,
            outline_bg,
            outline_border,
            outline_hover,
            outline_active,
            danger_text,
            primary_bg,
            primary_hover,
            primary_active,
            primary_ring,
            checkbox_border,
        ): (
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
            Hsla,
        ) = match theme.appearance {
            Appearance::Light => (
                hsla(0.0, 0.0, 0.96, 0.95),
                hsla(0.0, 0.0, 0.0, 0.10),
                hsla(0.0, 0.0, 0.0, 0.03),
                hsla(0.0, 0.0, 0.0, 0.14),
                hsla(0.0, 0.0, 0.0, 0.07),
                hsla(0.0, 0.0, 0.0, 0.11),
                rgb(0xdc2626).into(),
                rgb(0x007aff).into(),
                rgb(0x006ce6).into(),
                rgb(0x005ec4).into(),
                hsla(211.0 / 360.0, 1.0, 0.50, 0.45),
                hsla(0.0, 0.0, 0.0, 0.28),
            ),
            Appearance::Dark => (
                hsla(220.0 / 360.0, 0.06, 0.14, 0.94),
                hsla(0.0, 0.0, 1.0, 0.12),
                hsla(0.0, 0.0, 1.0, 0.04),
                hsla(0.0, 0.0, 1.0, 0.14),
                hsla(0.0, 0.0, 1.0, 0.09),
                hsla(0.0, 0.0, 1.0, 0.14),
                rgb(0xff453a).into(),
                rgb(0x0a84ff).into(),
                rgb(0x1f8fff).into(),
                rgb(0x0070e0).into(),
                hsla(210.0 / 360.0, 1.0, 0.65, 0.55),
                hsla(0.0, 0.0, 1.0, 0.28),
            ),
        };

        let tooltip_detail = format!("From: {source}\nTo: {destination}");
        let primary_label = if rename_expanded {
            "Rename"
        } else {
            "Keep Both"
        };

        let card = div()
            .flex()
            .flex_col()
            .items_center()
            .w_full()
            .max_w(px(320.0))
            .pt(px(22.0))
            .pb(px(14.0))
            .px(px(18.0))
            .bg(card_bg)
            .border_1()
            .border_color(card_border)
            .rounded(px(16.0))
            .shadow(theme.shadow_modal())
            .key_context("TransferConflictModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(Self::handle_transfer_conflict_key))
            .child(
                icon(IconName::File, theme.colors.text_muted)
                    .w(px(34.0))
                    .h(px(34.0)),
            )
            .child(
                div()
                    .id("conflict-title-anchor")
                    .mt(px(14.0))
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_role(&theme, theme.typography.title)
                    .text_size(px(16.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.colors.text)
                    .tooltip(macsftp_ui::text_tooltip(tooltip_detail.clone()))
                    .child(format!("Replace “{}”?", middle_truncate(&file_name, 26))),
            )
            .child(
                div()
                    .id("conflict-subtitle-anchor")
                    .mt(px(6.0))
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_role(&theme, theme.typography.secondary)
                    .text_size(px(13.0))
                    .text_color(theme.colors.text_muted)
                    .tooltip(macsftp_ui::text_tooltip(tooltip_detail))
                    .child(subtitle),
            )
            .when(has_dest_details, |card| {
                card.child(
                    div()
                        .mt(px(10.0))
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme.colors.surface)
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .text_role(&theme, theme.typography.secondary)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(div().text_color(theme.colors.text_muted).child("Existing"))
                                .child(
                                    div()
                                        .text_color(theme.colors.text)
                                        .truncate()
                                        .child(comparison.existing_line.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .text_color(theme.colors.text_muted)
                                        .child("Incoming")
                                        .when_some(comparison.incoming_badge, |row, badge| {
                                            let badge_color = match badge {
                                                "Newer" => theme.colors.success,
                                                "Older" => theme.colors.warning,
                                                _ => theme.colors.text_muted,
                                            };
                                            row.child(
                                                div()
                                                    .text_color(badge_color)
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(badge),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_color(theme.colors.text)
                                        .truncate()
                                        .child(comparison.incoming_line.clone()),
                                ),
                        ),
                )
            })
            .when(show_apply_to_all, |card| {
                card.child(
                    Button::new("conflict-apply-all")
                        .mt(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(7.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(6.0))
                        .cursor_default()
                        .accessibility_label(apply_label.clone())
                        .focus_visible(|style| style.border_1().border_color(primary_ring))
                        .on_click(cx.listener(|workspace, _event, _window, cx| {
                            workspace.modal_inputs.conflict_apply_to_all =
                                !workspace.modal_inputs.conflict_apply_to_all;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .size(px(14.0))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(if apply_to_all {
                                    primary_bg
                                } else {
                                    checkbox_border
                                })
                                .when(apply_to_all, |box_el| {
                                    box_el.bg(primary_bg).child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.colors.text_on_accent)
                                            .child("✓"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_role(&theme, theme.typography.secondary)
                                .text_size(px(13.0))
                                .text_color(theme.colors.text_muted)
                                .child(apply_label),
                        ),
                )
            })
            .when(rename_expanded, |card| {
                card.child(
                    div()
                        .mt(px(12.0))
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(self.render_text_input(
                            TextInputTarget::ConflictRename(prompt.request_id),
                            "conflict-rename-input",
                            cx,
                        ))
                        .when_some(
                            self.modal_inputs.conflict_rename_error.clone(),
                            |wrap, error| {
                                wrap.child(
                                    div()
                                        .text_center()
                                        .text_role(&theme, theme.typography.secondary)
                                        .text_color(theme.colors.error)
                                        .child(error),
                                )
                            },
                        ),
                )
            })
            .child(
                div()
                    .mt(px(18.0))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        Button::new("conflict-rename")
                            .w_full()
                            .h(px(34.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(primary_ring)
                            .bg(primary_bg)
                            .cursor_default()
                            .text_role(&theme, theme.typography.body_medium)
                            .text_size(px(14.0))
                            .text_color(theme.colors.text_on_accent)
                            .hover(move |style| style.bg(primary_hover))
                            .active(move |style| style.bg(primary_active))
                            .focus_visible(move |style| style.border_color(primary_ring))
                            .accessibility_label(primary_label)
                            .on_click(cx.listener(move |workspace, _event, window, cx| {
                                workspace.submit_transfer_rename(apply_to_all, window, cx);
                            }))
                            .child(primary_label),
                    )
                    .child({
                        let prompt = prompt.clone();
                        Button::new("conflict-overwrite")
                            .w_full()
                            .h(px(34.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(outline_border)
                            .bg(outline_bg)
                            .cursor_default()
                            .text_role(&theme, theme.typography.body_medium)
                            .text_size(px(14.0))
                            .text_color(danger_text)
                            .hover(move |style| style.bg(outline_hover))
                            .active(move |style| style.bg(outline_active))
                            .focus_visible(move |style| style.border_color(primary_ring))
                            .accessibility_label("Replace")
                            .on_click(cx.listener(move |workspace, _event, window, cx| {
                                workspace.resolve_transfer_conflict(
                                    &prompt,
                                    ConflictDecision::Overwrite { apply_to_all },
                                    window,
                                    cx,
                                );
                            }))
                            .child("Replace")
                    })
                    .child({
                        let prompt = prompt.clone();
                        Button::new("conflict-skip")
                            .w_full()
                            .h(px(34.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(outline_border)
                            .bg(outline_bg)
                            .cursor_default()
                            .text_role(&theme, theme.typography.body_medium)
                            .text_size(px(14.0))
                            .text_color(theme.colors.text)
                            .hover(move |style| style.bg(outline_hover))
                            .active(move |style| style.bg(outline_active))
                            .focus_visible(move |style| style.border_color(primary_ring))
                            .accessibility_label("Skip")
                            .on_click(cx.listener(move |workspace, _event, window, cx| {
                                workspace.resolve_transfer_conflict(
                                    &prompt,
                                    ConflictDecision::Skip { apply_to_all },
                                    window,
                                    cx,
                                );
                            }))
                            .child("Skip")
                    })
                    .child(div().mt(px(4.0)).w_full().h(px(1.0)).bg(card_border))
                    .child({
                        let prompt = prompt.clone();
                        Button::new("conflict-cancel")
                            .w_full()
                            .h(px(32.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .cursor_default()
                            .text_role(&theme, theme.typography.body)
                            .text_size(px(14.0))
                            .text_color(theme.colors.text_muted)
                            .hover(move |style| style.bg(outline_bg))
                            .active(move |style| style.bg(outline_hover))
                            .focus_visible(move |style| style.border_1().border_color(primary_ring))
                            .accessibility_label("Cancel")
                            .on_click(cx.listener(move |workspace, _event, window, cx| {
                                workspace.resolve_transfer_conflict(
                                    &prompt,
                                    ConflictDecision::CancelJob,
                                    window,
                                    cx,
                                );
                            }))
                            .child("Cancel")
                    }),
            );

        Some(
            modal_scrim("transfer-conflict-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }

    /// Confirm deleting a saved connection profile (Settings or Connect form).
    pub(crate) fn render_profile_delete_confirm_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let open = self.settings.profile_delete_confirm.is_some();
        let fade = OverlayFade::sample("profile-delete-confirm", open, window, cx);
        let profile_id = self.settings.profile_delete_confirm?;
        let (title, subtitle) = {
            let profile = cx.resources().profiles.find_profile(profile_id)?;
            (
                format!("Delete \u{201C}{}\u{201D}?", profile.name),
                format!("Server {}@{}.", profile.username, profile.host),
            )
        };
        let theme = cx.theme().clone();

        let card = native_modal_card(&theme, 292.0)
            .items_center()
            .key_context("ProfileDeleteConfirmModal")
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(|workspace, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    workspace.cancel_delete_profile(window, cx);
                } else if event.keystroke.key == "enter" && event.keystroke.modifiers.platform {
                    cx.stop_propagation();
                    workspace.confirm_delete_profile(window, cx);
                }
            }))
            .child(
                icon(IconName::Server, theme.colors.text_muted)
                    .w(px(36.0))
                    .h(px(36.0)),
            )
            .child(
                div()
                    .mt(px(14.0))
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_role(&theme, theme.typography.title)
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.colors.text)
                    .child(title),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .w_full()
                    .text_center()
                    .truncate()
                    .text_role(&theme, theme.typography.body)
                    .text_color(theme.colors.text_muted)
                    .child(subtitle),
            )
            .child(
                div()
                    .mt(px(20.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        native_modal_button(
                            "profile-delete-cancel",
                            "Cancel",
                            NativeModalButtonRole::Secondary,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.cancel_delete_profile(window, cx);
                            },
                        )),
                    )
                    .child(
                        native_modal_button(
                            "profile-delete-confirm",
                            "Delete",
                            NativeModalButtonRole::Destructive,
                            &theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(
                            |workspace, _event, window, cx| {
                                workspace.confirm_delete_profile(window, cx);
                            },
                        )),
                    ),
            );

        Some(
            modal_scrim("profile-delete-confirm-scrim", &theme, fade.opacity())
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod conflict_tests {
    use macsftp_core::Timestamp;
    use std::time::{Duration, UNIX_EPOCH};

    use super::conflict_comparison_summary;

    #[test]
    fn conflict_summary_shows_full_timestamp_and_newer_badge() {
        let older = Timestamp::from_secs_since_epoch(1_700_000_000); // 2023-11-14 22:13
        let newer = Timestamp::from_secs_since_epoch(1_700_086_400); // 2023-11-15 22:13
        let summary = conflict_comparison_summary(Some(2048), Some(newer), Some(1024), Some(older));
        assert_eq!(summary.incoming_badge, Some("Newer"));
        assert!(summary.incoming_line.contains("2023-11-15 22:13"));
        assert!(summary.existing_line.contains("2023-11-14 22:13"));
    }

    #[test]
    fn conflict_summary_detects_older_and_same_time_to_seconds() {
        let early = Timestamp::from_secs_since_epoch(1_700_000_000);
        let late = Timestamp::from_secs_since_epoch(1_700_000_060);
        assert_eq!(
            conflict_comparison_summary(None, Some(early), None, Some(late)).incoming_badge,
            Some("Older")
        );

        let with_nanos = Timestamp::from_system_time(
            UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_nanos(500_000),
        );
        assert_eq!(
            conflict_comparison_summary(Some(512), Some(with_nanos), Some(512), Some(early))
                .incoming_badge,
            Some("Same time")
        );
    }

    #[test]
    fn conflict_summary_handles_missing_metadata() {
        let summary = conflict_comparison_summary(None, None, None, None);
        assert_eq!(summary.existing_line, "Details unavailable");
        assert_eq!(summary.incoming_line, "Details unavailable");
        assert_eq!(summary.incoming_badge, None);

        let source_only = conflict_comparison_summary(
            Some(100),
            Some(Timestamp::from_secs_since_epoch(1_700_000_000)),
            None,
            None,
        );
        assert_eq!(source_only.existing_line, "Details unavailable");
        assert!(source_only.incoming_line.contains("2023-11-14 22:13"));
        assert_eq!(source_only.incoming_badge, None);
    }
}
