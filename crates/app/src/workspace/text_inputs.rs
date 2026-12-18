use std::collections::HashSet;

use gpui_kit::base::input::InputEvent;
use gpui_kit::{Context, ElementId, IntoElement, Window};
use macsftp_core::{ConflictRequestId, PaneSlot};
use macsftp_ui::{PlainInput, plain_text_field};

use super::profiles::SettingsSection;
use super::{Workspace, WorkspaceSurface};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TextInputTarget {
    ProfileFilter,
    UploadBandwidthLimit,
    DownloadBandwidthLimit,
    TransferExcludePattern,
    GoToPath,
    ConflictRename(ConflictRequestId),
    InlineEdit,
    ChmodOctal,
    DirectorySearchQuery,
    CommandPalette,
    LeftFilter,
    RightFilter,
}

impl Workspace {
    pub(crate) fn prepare_text_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut drafts = Vec::new();
        if self.surface == WorkspaceSurface::Settings
            && self.settings.section == SettingsSection::Profiles
        {
            drafts.push((
                TextInputTarget::ProfileFilter,
                self.settings.profile_filter.value().to_string(),
                "Filter saved connections…",
            ));
        }
        if self.surface == WorkspaceSurface::Settings
            && self.settings.section == SettingsSection::General
        {
            self.sync_bandwidth_limit_inputs_if_needed(cx);
            drafts.push((
                TextInputTarget::UploadBandwidthLimit,
                self.settings.upload_limit_input.value().to_string(),
                "Unlimited",
            ));
            drafts.push((
                TextInputTarget::DownloadBandwidthLimit,
                self.settings.download_limit_input.value().to_string(),
                "Unlimited",
            ));
            drafts.push((
                TextInputTarget::TransferExcludePattern,
                self.settings.exclude_pattern_input.value().to_string(),
                "e.g. .DS_Store, node_modules/, *.log",
            ));
        }
        if self.go_to_path.open {
            drafts.push((
                TextInputTarget::GoToPath,
                self.go_to_path.input.value().to_string(),
                "Full folder path",
            ));
        }
        if self.modal_inputs.conflict_rename_expanded
            && let Some(prompt) = self.active_transfer_conflict_prompt()
        {
            drafts.push((
                TextInputTarget::ConflictRename(prompt.request_id),
                self.modal_inputs.conflict_rename.value().to_string(),
                "Enter a new name",
            ));
        }
        if let Some(edit) = &self.modal_inputs.inline_edit {
            drafts.push((
                TextInputTarget::InlineEdit,
                edit.input.value().to_string(),
                "Enter a name",
            ));
        }
        if let Some(chmod) = &self.modal_inputs.chmod_modal {
            drafts.push((
                TextInputTarget::ChmodOctal,
                chmod.octal_input.value().to_string(),
                "755",
            ));
        }
        if let Some(search) = &self.modal_inputs.directory_search {
            drafts.push((
                TextInputTarget::DirectorySearchQuery,
                search.query.value().to_string(),
                "Name or pattern (e.g. *.log)…",
            ));
        }
        if self.palette.open {
            drafts.push((
                TextInputTarget::CommandPalette,
                self.palette.input.value().to_string(),
                "Find an action…",
            ));
        }
        for (slot, target) in [
            (PaneSlot::Left, TextInputTarget::LeftFilter),
            (PaneSlot::Right, TextInputTarget::RightFilter),
        ] {
            if self.pane_filter(slot).explicit_focus {
                drafts.push((
                    target,
                    self.pane_filter(slot).input.value().to_string(),
                    "Filter by name…",
                ));
            }
        }
        let active: HashSet<_> = drafts.iter().map(|(target, _, _)| *target).collect();
        self.text_inputs.retain(|target, _| active.contains(target));
        for (target, value, placeholder) in drafts {
            let fresh = !self.text_inputs.contains_key(&target);
            let input = self.text_inputs.entry(target).or_insert_with(|| {
                PlainInput::new(
                    &value,
                    placeholder,
                    window,
                    cx,
                    move |workspace, input, event, window, cx| {
                        if workspace
                            .text_inputs
                            .get(&target)
                            .is_none_or(|binding| binding.state() != input)
                        {
                            return;
                        }
                        match event {
                            InputEvent::Change => {
                                let value = input.read(cx).value().to_string();
                                match target {
                                    TextInputTarget::ProfileFilter => {
                                        workspace.settings.profile_filter.set_value(value);
                                        workspace.settings.profile_list_scroll =
                                            gpui_kit::ScrollHandle::new();
                                    }
                                    TextInputTarget::UploadBandwidthLimit => {
                                        workspace.settings.upload_limit_input.set_value(value);
                                        workspace.commit_bandwidth_limits(cx);
                                    }
                                    TextInputTarget::DownloadBandwidthLimit => {
                                        workspace.settings.download_limit_input.set_value(value);
                                        workspace.commit_bandwidth_limits(cx);
                                    }
                                    TextInputTarget::TransferExcludePattern => {
                                        workspace.settings.exclude_pattern_input.set_value(value);
                                    }
                                    TextInputTarget::GoToPath if workspace.go_to_path.open => {
                                        workspace.go_to_path.input.set_value(value);
                                        workspace.go_to_path.error = None;
                                    }
                                    TextInputTarget::ConflictRename(request_id) => {
                                        if workspace
                                            .active_transfer_conflict_prompt()
                                            .is_some_and(|prompt| prompt.request_id == request_id)
                                        {
                                            workspace.modal_inputs.conflict_rename.set_value(value);
                                            workspace.modal_inputs.conflict_rename_error = None;
                                        }
                                    }
                                    TextInputTarget::InlineEdit => {
                                        if let Some(edit) =
                                            workspace.modal_inputs.inline_edit.as_mut()
                                        {
                                            edit.input.set_value(value);
                                            edit.error = None;
                                        }
                                    }
                                    TextInputTarget::ChmodOctal => {
                                        workspace.update_chmod_octal_input(value);
                                    }
                                    TextInputTarget::DirectorySearchQuery => {
                                        workspace.update_directory_search_query(value);
                                    }
                                    TextInputTarget::CommandPalette if workspace.palette.open => {
                                        workspace.palette.input.set_value(value);
                                        workspace.palette.selected = 0;
                                    }
                                    TextInputTarget::LeftFilter | TextInputTarget::RightFilter => {
                                        let slot = if target == TextInputTarget::LeftFilter {
                                            PaneSlot::Left
                                        } else {
                                            PaneSlot::Right
                                        };
                                        let filter = workspace.pane_filter_mut(slot);
                                        if filter.explicit_focus {
                                            filter.input.set_value(value.clone());
                                            filter.query = value;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            InputEvent::PressEnter {
                                secondary: false,
                                shift: false,
                            } => match target {
                                TextInputTarget::GoToPath => {
                                    workspace.submit_go_to_path(window, cx)
                                }
                                TextInputTarget::ConflictRename(request_id) => {
                                    if workspace
                                        .active_transfer_conflict_prompt()
                                        .is_some_and(|prompt| prompt.request_id == request_id)
                                    {
                                        workspace.submit_transfer_rename(
                                            workspace.modal_inputs.conflict_apply_to_all,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                                TextInputTarget::InlineEdit => {
                                    workspace.submit_inline_edit(window, cx)
                                }
                                TextInputTarget::ChmodOctal => {
                                    workspace.submit_chmod_modal(window, cx)
                                }
                                TextInputTarget::DirectorySearchQuery => {
                                    workspace.start_directory_search(cx)
                                }
                                TextInputTarget::TransferExcludePattern => {
                                    workspace.add_transfer_exclude_pattern(cx)
                                }
                                TextInputTarget::CommandPalette => {
                                    workspace.execute_palette_selected(window, cx)
                                }
                                _ => {}
                            },
                            InputEvent::Focus
                                if target == TextInputTarget::ProfileFilter
                                    && workspace
                                        .text_inputs
                                        .get(&target)
                                        .is_some_and(|binding| binding.is_focused(window, cx)) =>
                            {
                                workspace.settings.profile_filter_focused = true
                            }
                            InputEvent::Blur if target == TextInputTarget::ProfileFilter => {
                                workspace.settings.profile_filter_focused = false
                            }
                            _ => {}
                        }
                        cx.notify();
                    },
                )
            });
            input.sync(&value, window, cx);
            if fresh
                && !matches!(
                    target,
                    TextInputTarget::ProfileFilter
                        | TextInputTarget::UploadBandwidthLimit
                        | TextInputTarget::DownloadBandwidthLimit
                        | TextInputTarget::TransferExcludePattern
                )
            {
                input.focus(window, cx);
                // A pre-filled Go to Folder selects the path on creation: typing
                // replaces it, an arrow key keeps it for editing.
                if target == TextInputTarget::GoToPath && self.go_to_path.select_on_first_render {
                    self.go_to_path.select_on_first_render = false;
                    input.state().update(cx, |state, cx| {
                        state.select_all(window, cx);
                    });
                } else if matches!(
                    target,
                    TextInputTarget::ConflictRename(_) | TextInputTarget::ChmodOctal
                ) {
                    input.state().update(cx, |state, cx| {
                        state.select_all(window, cx);
                    });
                }
            }
        }
    }

    pub(crate) fn focus_text_input(
        &self,
        target: TextInputTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = self.text_inputs.get(&target) {
            input.focus(window, cx);
        }
    }

    pub(crate) fn render_text_input(
        &self,
        target: TextInputTarget,
        id: impl Into<ElementId>,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        plain_text_field(
            id,
            self.text_inputs
                .get(&target)
                .expect("visible ordinary inputs must be prepared before rendering"),
            cx,
        )
        .into_any_element()
    }
}
