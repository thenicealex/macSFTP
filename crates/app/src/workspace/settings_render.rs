use crate::resources::ActiveResources;
use crate::workspace::TextInputTarget;
use crate::workspace::Workspace;
use crate::workspace::profiles::{
    PassphrasePolicy, ProfileEditorField, ProfileRouteKind, SettingsSection, profile_list_label,
};
use gpui_kit::base::{Button, Toggle};
use gpui_kit::{
    App, ClickEvent, Context, IntoElement, ParentElement, Styled, Window, WindowControlArea, div,
    prelude::*, px, rgb,
};
use macsftp_core::{
    AuthMethodKind, ConnectionRoute, connection_route_label, host_transport_label,
    is_bidi_or_control,
};
use macsftp_storage::AppearancePreference;
use macsftp_ui::{
    ActiveTheme, Appearance, IconName, InputState, TextFieldModel, TextRoleExt, Theme, empty_state,
    icon, icon_button, ordinary_text_field, plain_text_field, text_button, text_field,
    text_tooltip,
};

/// Below this width Settings → Servers shows either the list or the editor.
pub(crate) const COMPACT_SETTINGS_MAX_WIDTH: f32 = 820.0;

impl crate::workspace::Workspace {
    pub(crate) fn render_settings(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        let canvas_bg = settings_canvas_bg(&theme);
        let selected_section = self.settings.section;
        let sidebar_item = |id: &'static str,
                            label: &'static str,
                            icon_name: IconName,
                            section: SettingsSection,
                            cx: &mut Context<Self>| {
            let selected = selected_section == section;
            Button::new(id)
                .w_full()
                .justify_start()
                .h(px(34.0))
                .px(px(12.0))
                .rounded(px(6.0))
                // The transparent border reserves the one pixel the focus ring
                // needs, so focusing never shifts the label.
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .bg(if selected {
                    theme.colors.element_selected
                } else {
                    gpui_kit::transparent_black()
                })
                .text_role(
                    &theme,
                    if selected {
                        theme.typography.body_medium
                    } else {
                        theme.typography.body
                    },
                )
                .text_color(if selected {
                    theme.colors.text
                } else {
                    theme.colors.text_muted
                })
                .when(!selected, |btn| {
                    btn.hover(|style| {
                        style
                            .bg(theme.colors.element_hover)
                            .text_color(theme.colors.text)
                    })
                })
                .focus_visible(|style| style.border_color(theme.colors.border_focused))
                .accessibility_label(label)
                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                    workspace.set_settings_section(section, cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(2.0)).h(px(14.0)).rounded_full().bg(if selected {
                            theme.colors.accent
                        } else {
                            gpui_kit::transparent_black()
                        }))
                        .child(icon(
                            icon_name,
                            if selected {
                                theme.colors.accent
                            } else {
                                theme.colors.text_muted
                            },
                        ))
                        .child(label),
                )
        };

        let body = match self.settings.section {
            SettingsSection::General => self.render_settings_general(window, cx),
            SettingsSection::Editor => self.render_settings_editor(window, cx),
            SettingsSection::Profiles => self.render_settings_profiles(window, cx),
        };

        div()
            .key_context("Settings")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .bg(canvas_bg)
            .child(
                div()
                    .relative()
                    .h(theme.sizes.tab_bar_height)
                    .flex_none()
                    .flex()
                    .items_center()
                    // Same transparent-titlebar strip as the tab bar: reserve
                    // room for the native traffic lights, drag moves window.
                    .window_control_area(WindowControlArea::Drag)
                    .px_3()
                    .bg(theme.colors.surface)
                    .border_b_1()
                    .border_color(theme.colors.border)
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(1.0))
                            .bg(theme.chrome_highlight()),
                    )
                    .child(
                        div()
                            .w(px(crate::workspace::render::TRAFFIC_LIGHT_RESERVE))
                            .flex_none(),
                    )
                    .child(
                        div()
                            .text_role(&theme, theme.typography.title)
                            .text_color(theme.colors.text)
                            .child("Settings"),
                    )
                    .child(div().flex_1())
                    .child(text_button("settings-done", "Done").on_click(cx.listener(
                        |workspace, _event, window, cx| {
                            workspace.leave_settings(window, cx);
                        },
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(196.0))
                            .flex_none()
                            .px(px(12.0))
                            .py(px(16.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .bg(theme.colors.surface)
                            .border_r_1()
                            .border_color(theme.colors.border)
                            .child(sidebar_item(
                                "settings-section-general",
                                "General",
                                IconName::Sliders,
                                SettingsSection::General,
                                cx,
                            ))
                            .child(sidebar_item(
                                "settings-section-editor",
                                "Editor",
                                IconName::File,
                                SettingsSection::Editor,
                                cx,
                            ))
                            .child(sidebar_item(
                                "settings-section-profiles",
                                "Servers",
                                IconName::Server,
                                SettingsSection::Profiles,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .bg(canvas_bg)
                            .children(self.config_error.clone().map(|error| {
                                div()
                                    .debug_selector(|| "settings-config-error".into())
                                    .mx_6()
                                    .mt_3()
                                    .px_3p5()
                                    .py_2p5()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(theme.colors.error)
                                    .bg(theme.colors.elevated_surface)
                                    .text_role(&theme, theme.typography.secondary)
                                    .text_color(theme.colors.error)
                                    .child(error)
                            }))
                            .child(body),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn render_settings_general(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        let selected_appearance = cx.resources().config.config().appearance;
        let confirm_delete = cx.resources().config.config().confirm_delete;
        let show_local_hidden_files = cx.resources().config.config().show_local_hidden_files;
        let show_remote_hidden_files = cx.resources().config.config().show_remote_hidden_files;
        let preserve_mtime = cx
            .resources()
            .config
            .config()
            .metadata_policy
            .preserve_mtime;
        let preserve_permissions = cx
            .resources()
            .config
            .config()
            .metadata_policy
            .preserve_permissions;
        let exclude_patterns = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        let transfer_notifications_enabled = cx
            .resources()
            .config
            .config()
            .transfer_notifications_enabled;

        let appearance_tile = |id: &'static str,
                               label: &'static str,
                               appearance: AppearancePreference,
                               cx: &mut Context<Self>| {
            let selected = selected_appearance == appearance;
            let preview = appearance_preview_thumbnail(appearance, selected, &theme);
            div()
                .id(id)
                .flex()
                .flex_col()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.set_appearance(appearance, window, cx);
                }))
                .child(preview)
                .child(
                    div()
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
                        .child(label),
                )
        };

        let weak = cx.weak_entity();
        let on_confirm_delete =
            settings_toggle_handler(weak.clone(), Workspace::set_confirm_delete_setting);
        let on_show_local_hidden =
            settings_toggle_handler(weak.clone(), Workspace::set_show_local_hidden_files_setting);
        let on_show_remote_hidden = settings_toggle_handler(
            weak.clone(),
            Workspace::set_show_remote_hidden_files_setting,
        );
        let on_preserve_mtime =
            settings_toggle_handler(weak.clone(), Workspace::set_metadata_preserve_mtime);
        let on_preserve_permissions =
            settings_toggle_handler(weak.clone(), Workspace::set_metadata_preserve_permissions);
        let on_transfer_notifications =
            settings_toggle_handler(weak, Workspace::set_transfer_notifications_enabled);

        let form = settings_page_shell(
            &self.workspace_focus,
            div()
                .max_w(px(620.0))
                .flex()
                .flex_col()
                .gap(px(24.0))
                .child(
                    div()
                        .px_1()
                        .text_role(&theme, theme.typography.title)
                        .text_color(theme.colors.text)
                        .child("General"),
                )
                .child(settings_section_card(
                    "Appearance",
                    "",
                    vec![
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.0))
                            .px(px(16.0))
                            .py(px(12.0))
                            .child(
                                div()
                                    .text_role(&theme, theme.typography.body_medium)
                                    .text_color(theme.colors.text)
                                    .child("Theme"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_none()
                                    .gap_3()
                                    .child(appearance_tile(
                                        "appearance-system",
                                        "Auto",
                                        AppearancePreference::System,
                                        cx,
                                    ))
                                    .child(appearance_tile(
                                        "appearance-light",
                                        "Light",
                                        AppearancePreference::Light,
                                        cx,
                                    ))
                                    .child(appearance_tile(
                                        "appearance-dark",
                                        "Dark",
                                        AppearancePreference::Dark,
                                        cx,
                                    )),
                            )
                            .into_any_element(),
                    ],
                    &theme,
                ))
                .child(settings_section_card(
                    "Behavior",
                    "",
                    vec![
                        settings_switch_row(
                            "settings-confirm-delete",
                            "Confirm before delete",
                            None,
                            confirm_delete,
                            on_confirm_delete,
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_switch_row(
                            "settings-show-local-hidden-files",
                            "Show hidden local files",
                            None,
                            show_local_hidden_files,
                            on_show_local_hidden,
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_switch_row(
                            "settings-show-remote-hidden-files",
                            "Show hidden server files",
                            None,
                            show_remote_hidden_files,
                            on_show_remote_hidden,
                            &theme,
                        ),
                    ],
                    &theme,
                ))
                .child(settings_section_card(
                    "Transfers",
                    "",
                    vec![
                        settings_switch_row(
                            "settings-preserve-mtime",
                            "Preserve modification time",
                            None,
                            preserve_mtime,
                            on_preserve_mtime,
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_switch_row(
                            "settings-preserve-permissions",
                            "Preserve permissions",
                            None,
                            preserve_permissions,
                            on_preserve_permissions,
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_switch_row(
                            "settings-transfer-notifications",
                            "Notify on background transfers",
                            Some("Show macOS notifications when transfers finish, fail, or need attention while no window is active."),
                            transfer_notifications_enabled,
                            on_transfer_notifications,
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_action_row(
                            "Upload speed limit (KB/s)",
                            Some("Leave blank or 0 for unlimited."),
                            div()
                                .w(px(120.0))
                                .child(self.render_text_input(
                                    crate::workspace::TextInputTarget::UploadBandwidthLimit,
                                    "settings-upload-limit-input",
                                    cx,
                                ))
                                .into_any_element(),
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_action_row(
                            "Download speed limit (KB/s)",
                            Some("Leave blank or 0 for unlimited."),
                            div()
                                .w(px(120.0))
                                .child(self.render_text_input(
                                    crate::workspace::TextInputTarget::DownloadBandwidthLimit,
                                    "settings-download-limit-input",
                                    cx,
                                ))
                                .into_any_element(),
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        self.render_transfer_exclude_rules_row(&exclude_patterns, &theme, cx),
                    ],
                    &theme,
                ))
                .child(settings_section_card(
                    "Diagnostics",
                    "",
                    vec![
                        settings_action_row(
                            "Diagnostic logs",
                            None,
                            text_button("open-log-folder", "Show Logs")
                                .on_click(cx.listener(|workspace, _event, _window, cx| {
                                    workspace.open_log_folder(cx);
                                }))
                                .into_any_element(),
                            &theme,
                        ),
                        settings_inset_divider(&theme),
                        settings_action_row(
                            "Version details",
                            None,
                            text_button("copy-version", "Copy Version Info")
                                .on_click(cx.listener(|workspace, _event, _window, cx| {
                                    workspace.copy_version_info(cx);
                                }))
                                .into_any_element(),
                            &theme,
                        ),
                    ],
                    &theme,
                )),
        );

        macsftp_ui::scroll_area(
            "settings-general-scroll",
            form,
            &self.settings.general_scroll,
            &self.settings.general_scrollbar,
            window,
            cx,
        )
        .into_any_element()
    }

    pub(crate) fn render_settings_editor(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();

        let file_editor_card = settings_section_card(
            "Default Editor",
            "",
            vec![
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("settings-external-editor")
                            .on_click(cx.listener(|workspace, _event, window, cx| {
                                workspace.focus_external_editor(window, cx);
                            }))
                            .child(ordinary_text_field(
                                "settings-external-editor-input",
                                &self.settings.external_editor_input,
                            )),
                    )
                    .into_any_element(),
            ],
            &theme,
        );

        let editor_rules_card = settings_section_card(
            "File Associations",
            "",
            vec![self.render_editor_rules(cx)],
            &theme,
        );

        let form = settings_page_shell(
            &self.workspace_focus,
            div()
                .max_w(px(620.0))
                .flex()
                .flex_col()
                .gap(px(24.0))
                .child(
                    div()
                        .px_1()
                        .text_role(&theme, theme.typography.title)
                        .text_color(theme.colors.text)
                        .child("Editor"),
                )
                .child(file_editor_card)
                .child(editor_rules_card),
        );

        macsftp_ui::scroll_area(
            "settings-editor-scroll",
            form,
            &self.settings.editor_page_scroll,
            &self.settings.editor_page_scrollbar,
            window,
            cx,
        )
        .into_any_element()
    }

    fn update_config_setting(
        &mut self,
        label: &'static str,
        cx: &mut Context<Self>,
        apply: impl FnOnce(
            &mut macsftp_storage::ConfigStore,
        ) -> Result<(), macsftp_storage::ConfigError>,
    ) {
        let result = apply(&mut cx.resources_mut().config);
        self.finish_config_change(result, label, cx);
        cx.notify();
    }

    pub(crate) fn set_confirm_delete_setting(
        &mut self,
        confirm_delete: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("confirm_delete", cx, |config| {
            config.set_confirm_delete(confirm_delete)
        });
    }

    pub(crate) fn set_show_local_hidden_files_setting(
        &mut self,
        show_local_hidden_files: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("show_local_hidden_files", cx, |config| {
            config.set_show_local_hidden_files(show_local_hidden_files)
        });
    }

    pub(crate) fn set_show_remote_hidden_files_setting(
        &mut self,
        show_remote_hidden_files: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("show_remote_hidden_files", cx, |config| {
            config.set_show_remote_hidden_files(show_remote_hidden_files)
        });
    }

    pub(crate) fn set_metadata_preserve_mtime(
        &mut self,
        preserve_mtime: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("metadata preserve_mtime", cx, |config| {
            config.set_metadata_preserve_mtime(preserve_mtime)
        });
    }

    pub(crate) fn set_metadata_preserve_permissions(
        &mut self,
        preserve_permissions: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("metadata preserve_permissions", cx, |config| {
            config.set_metadata_preserve_permissions(preserve_permissions)
        });
    }

    pub(crate) fn set_transfer_notifications_enabled(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_config_setting("transfer_notifications_enabled", cx, |config| {
            config.set_transfer_notifications_enabled(enabled)
        });
    }

    pub(crate) fn sync_bandwidth_limit_inputs_if_needed(&mut self, cx: &gpui_kit::App) {
        if self.settings.bandwidth_inputs_synced {
            return;
        }
        let limits = cx.resources().config.config().transfer_bandwidth_limits;
        self.settings.upload_limit_input.set_value(
            limits
                .upload_kbps
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        self.settings.download_limit_input.set_value(
            limits
                .download_kbps
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        self.settings.bandwidth_inputs_synced = true;
    }

    pub(crate) fn commit_bandwidth_limits(&mut self, cx: &mut Context<Self>) {
        fn parse_kbps(raw: &str) -> Result<Option<u64>, &'static str> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let value = trimmed.parse::<u64>().map_err(
                |_| "Speed limits must be whole numbers in KB/s (or blank for unlimited).",
            )?;
            Ok((value > 0).then_some(value))
        }

        let upload_kbps = match parse_kbps(self.settings.upload_limit_input.value()) {
            Ok(value) => value,
            Err(message) => {
                self.config_error = Some(message.into());
                cx.notify();
                return;
            }
        };
        let download_kbps = match parse_kbps(self.settings.download_limit_input.value()) {
            Ok(value) => value,
            Err(message) => {
                self.config_error = Some(message.into());
                cx.notify();
                return;
            }
        };
        let limits = macsftp_core::TransferBandwidthLimitConfig {
            upload_kbps,
            download_kbps,
        };
        self.update_config_setting("transfer_bandwidth_limits", cx, |config| {
            config.set_transfer_bandwidth_limits(limits)
        });
        let _ = self.send_command(
            macsftp_core::AppCommand::SetTransferBandwidthLimits(limits.to_limits()),
            cx,
        );
    }

    fn render_transfer_exclude_rules_row(
        &self,
        patterns: &[String],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let mut active_chips = div().flex().flex_wrap().items_center().gap(px(6.0));
        if patterns.is_empty() {
            active_chips = active_chips.child(
                div()
                    .text_role(theme, theme.typography.label)
                    .text_color(theme.colors.text_muted)
                    .child("No exclusion rules configured."),
            );
        } else {
            for (index, pattern) in patterns.iter().enumerate() {
                let chip_id: gpui_kit::SharedString = format!("exclude-rule-chip-{index}").into();
                active_chips = active_chips.child(
                    div()
                        .id(chip_id)
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(theme.colors.elevated_surface)
                        .border_1()
                        .border_color(theme.colors.border)
                        .text_role(theme, theme.typography.label)
                        .font_family(theme.fonts.mono_family.clone())
                        .text_color(theme.colors.text)
                        .cursor_pointer()
                        .tooltip(text_tooltip("Click to remove rule"))
                        .on_click(cx.listener(move |workspace, _event, _window, cx| {
                            workspace.remove_transfer_exclude_pattern(index, cx);
                        }))
                        .child(pattern.clone())
                        .child(div().text_color(theme.colors.text_muted).child("×")),
                );
            }
        }

        let mut preset_chips = div().flex().flex_wrap().items_center().gap(px(6.0));
        let mut has_unadded_presets = false;
        for preset in macsftp_core::DEFAULT_TRANSFER_EXCLUDE_PRESETS {
            let already_present = patterns
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(preset));
            if already_present {
                continue;
            }
            has_unadded_presets = true;
            let preset_str = *preset;
            let preset_id: gpui_kit::SharedString = format!("exclude-preset-{preset_str}").into();
            preset_chips = preset_chips.child(
                div()
                    .id(preset_id)
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(theme.colors.surface)
                    .border_1()
                    .border_color(theme.colors.border)
                    .hover(|style| style.bg(theme.colors.element_hover))
                    .text_role(theme, theme.typography.label)
                    .font_family(theme.fonts.mono_family.clone())
                    .text_color(theme.colors.text_muted)
                    .cursor_pointer()
                    .on_click(cx.listener(move |workspace, _event, _window, cx| {
                        workspace.add_transfer_exclude_preset(preset_str, cx);
                    }))
                    .child(format!("+ {preset_str}")),
            );
        }

        let mut container = div()
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_role(theme, theme.typography.body)
                            .text_color(theme.colors.text)
                            .child("Exclude from folder transfers"),
                    )
                    .child(
                        div()
                            .text_role(theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Comma-separated glob names (* / ?); trailing / matches folders only. Explicitly selected items are still transferred."),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().min_w_0().child(self.render_text_input(
                        TextInputTarget::TransferExcludePattern,
                        "settings-exclude-pattern-input",
                        cx,
                    )))
                    .child(
                        text_button("settings-add-exclude-pattern", "Add").on_click(cx.listener(
                            |workspace, _event, _window, cx| {
                                workspace.add_transfer_exclude_pattern(cx);
                            },
                        )),
                    ),
            )
            .child(active_chips);

        if has_unadded_presets {
            container = container.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_role(theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Presets:"),
                    )
                    .child(preset_chips),
            );
        }

        container.into_any_element()
    }

    pub(crate) fn add_transfer_exclude_pattern(&mut self, cx: &mut Context<Self>) {
        let raw = self.settings.exclude_pattern_input.value().to_string();
        let parts: Vec<&str> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return;
        }
        let mut normalized = Vec::with_capacity(parts.len());
        for part in parts {
            match macsftp_core::normalize_exclude_pattern(part) {
                Some(pattern) => normalized.push(pattern),
                None => {
                    self.config_error = Some(
                        "Exclude rules must be single file or folder names (use trailing / for folders, no nested paths)."
                            .into(),
                    );
                    cx.notify();
                    return;
                }
            }
        }
        let mut updated = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        updated.extend(normalized);
        self.update_config_setting("transfer_exclude_patterns", cx, |config| {
            config.set_transfer_exclude_patterns(updated)
        });
        if self.config_error.is_none() {
            self.settings.exclude_pattern_input.clear();
        }
    }

    pub(crate) fn add_transfer_exclude_preset(&mut self, preset: &str, cx: &mut Context<Self>) {
        let mut updated = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        updated.push(preset.to_string());
        self.update_config_setting("transfer_exclude_patterns", cx, |config| {
            config.set_transfer_exclude_patterns(updated)
        });
    }

    pub(crate) fn remove_transfer_exclude_pattern(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut updated = cx
            .resources()
            .config
            .config()
            .transfer_exclude_patterns
            .clone();
        if index >= updated.len() {
            return;
        }
        updated.remove(index);
        self.update_config_setting("transfer_exclude_patterns", cx, |config| {
            config.set_transfer_exclude_patterns(updated)
        });
    }

    /// Focus the Settings → Editor external-editor field (click or key entry).
    pub(crate) fn focus_external_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings
            .external_editor_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Persist the External editor field to config on every edit. An empty
    /// value (after trim) clears the override (`None`); otherwise the trimmed
    /// value is stored. Mirrors the other config setters' error handling.
    pub(crate) fn commit_external_editor(&mut self, cx: &mut Context<Self>) {
        let trimmed = self
            .settings
            .external_editor_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if trimmed.chars().any(is_bidi_or_control) {
            self.config_error = Some("Editor command contains invalid characters.".into());
            cx.notify();
            return;
        }
        let editor = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        let result = cx.resources_mut().config.set_external_editor(editor);
        self.record_config_result(result, "external_editor");
    }

    pub(crate) fn render_editor_rules(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        let rules = cx.resources().config.config().editor_rules.clone();

        let mut content = div().flex().flex_col();

        if rules.is_empty() {
            content = content.child(
                div()
                    .p(px(16.0))
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.text_muted)
                    .child("No file associations configured."),
            );
        } else {
            for (index, rule) in rules.iter().enumerate() {
                if index > 0 {
                    content = content.child(settings_inset_divider(&theme));
                }
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(16.0))
                        .py(px(12.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_1()
                                .min_w_0()
                                .gap_2p5()
                                .child(
                                    div()
                                        .id(("editor-rule-pattern", index))
                                        .flex_none()
                                        .max_w(px(180.0))
                                        .truncate()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(5.0))
                                        .bg(theme.colors.element_active)
                                        .text_role(&theme, theme.typography.mono)
                                        .text_color(theme.colors.text)
                                        .tooltip(text_tooltip(rule.pattern.clone()))
                                        .child(rule.pattern.clone()),
                                )
                                .child(
                                    div()
                                        .id(("editor-rule-app", index))
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_role(&theme, theme.typography.body_medium)
                                        .text_color(theme.colors.text)
                                        .tooltip(text_tooltip(rule.app_name.clone()))
                                        .child(rule.app_name.clone()),
                                ),
                        )
                        .child(
                            icon_button(("remove-rule", index), IconName::Trash, "Remove rule")
                                .icon_color(theme.colors.text_muted)
                                .on_click(cx.listener(move |workspace, _event, _window, cx| {
                                    workspace.remove_editor_rule(index, cx);
                                })),
                        ),
                );
            }
        }

        let add_form = div()
            .border_t_1()
            .border_color(theme.colors.border)
            .px(px(16.0))
            .py(px(12.0))
            .bg(settings_canvas_bg(&theme))
            .flex()
            .gap(px(8.0))
            .items_center()
            .child(div().w(px(140.0)).flex_none().child(ordinary_text_field(
                "new-rule-pattern",
                &self.settings.new_rule_pattern,
            )))
            .child(div().flex_1().min_w_0().child(ordinary_text_field(
                "new-rule-app",
                &self.settings.new_rule_app,
            )))
            .child(
                text_button("add-editor-rule-button", "Add")
                    .primary(true)
                    .on_click(cx.listener(|workspace, _event, window, cx| {
                        workspace.add_editor_rule(window, cx);
                    })),
            );

        content.child(add_form).into_any_element()
    }

    pub(crate) fn add_editor_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self
            .settings
            .new_rule_pattern
            .read(cx)
            .value()
            .trim()
            .to_string();
        let app_name = self
            .settings
            .new_rule_app
            .read(cx)
            .value()
            .trim()
            .to_string();

        if pattern.is_empty() || app_name.is_empty() {
            self.config_error = Some("Enter both a pattern and an app name.".into());
            cx.notify();
            return;
        }

        if pattern.chars().any(is_bidi_or_control) || app_name.chars().any(is_bidi_or_control) {
            self.config_error =
                Some("Rule pattern and app name cannot contain control characters.".into());
            cx.notify();
            return;
        }

        let mut rules = cx.resources().config.config().editor_rules.clone();
        rules.push(macsftp_core::EditorRule { pattern, app_name });
        macsftp_core::sort_editor_rules(&mut rules);

        let result = cx.resources_mut().config.set_editor_rules(rules);
        if self.finish_config_change(result, "editor rules", cx) {
            self.settings
                .new_rule_pattern
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.settings
                .new_rule_app
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    pub(crate) fn remove_editor_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut rules = cx.resources().config.config().editor_rules.clone();
        if index < rules.len() {
            rules.remove(index);
            macsftp_core::sort_editor_rules(&mut rules);
            let result = cx.resources_mut().config.set_editor_rules(rules);
            self.finish_config_change(result, "editor rules after removal", cx);
            cx.notify();
        }
    }

    /// Settings → Profiles: list on the left, editor form on the right.
    pub(crate) fn render_settings_profiles(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        // Below this window width the profile editor's detail pane leaves a
        // side-by-side field under ~240 pt, so labels stack above their fields
        // instead of squeezing the values.
        let compact_editor = window.viewport_size().width < px(COMPACT_SETTINGS_MAX_WIDTH);
        let profiles = cx.resources().profiles.profiles().to_vec();
        let total_count = profiles.len();
        let filtered = self.filtered_profiles(&profiles);
        let filtered_count = filtered.len();
        let filter_active = !self.settings.profile_filter.value().trim().is_empty();
        let selected_id = self.settings.selected_profile_id;
        let editing_new = self
            .settings
            .profile_editor
            .as_ref()
            .is_some_and(|editor| editor.is_new);

        // Materialize rows before the editor borrow of `cx` (listeners capture).
        let list_rows: Vec<_> = filtered
            .into_iter()
            .map(|profile| {
                let profile_id = profile.id;
                let selected = selected_id == Some(profile_id) && !editing_new;
                let tailnet = self.settings.tailnet.hosts.as_ref();
                let full_label = profile_list_label(profile, tailnet);
                let endpoint = format!("{}@{}", profile.username, profile.host);
                let port = format!(":{}", profile.port);
                let route_label = connection_route_label(&profile.route);
                let transport_label = host_transport_label(&profile.host, tailnet);
                let profile_name = div()
                    .truncate()
                    .text_role(
                        &theme,
                        if selected {
                            theme.typography.body_medium
                        } else {
                            theme.typography.body
                        },
                    )
                    .text_color(theme.colors.text)
                    .child(profile.name.clone());
                let profile_endpoint = div().min_w_0().truncate().child(endpoint);
                let profile_port = div()
                    .flex_none()
                    .text_role(&theme, theme.typography.mono)
                    .text_color(theme.colors.text_muted)
                    .child(port);
                let row = div()
                    .min_h(px(64.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px(px(12.0))
                    .py(px(10.0))
                    .cursor_pointer()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(if selected {
                        theme.colors.accent
                    } else {
                        theme.colors.border
                    })
                    .bg(if selected {
                        theme.colors.element_selected
                    } else {
                        theme.colors.elevated_surface
                    });
                let row = if selected {
                    row.id("settings-selected-profile-row")
                } else {
                    row.id(("settings-profile-row", profile_id.0))
                };
                row.tooltip(text_tooltip(full_label))
                    .hover(|style| style.border_color(theme.colors.accent))
                    .on_click(cx.listener(move |workspace, _event, _window, cx| {
                        workspace.select_profile_in_settings(profile_id, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(profile_name)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .min_w_0()
                                    .gap_1()
                                    .text_role(&theme, theme.typography.secondary)
                                    .text_color(theme.colors.text_muted)
                                    .child(profile_endpoint)
                                    .child(profile_port),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(2.0))
                            .flex_none()
                            .child(server_tag(route_label, &theme))
                            .child(server_tag(transport_label, &theme)),
                    )
                    .into_any_element()
            })
            .collect();

        let list_body: gpui_kit::AnyElement = if total_count == 0 {
            empty_state(
                "No servers",
                vec![
                    text_button("settings-empty-new-profile", "Add Server").on_click(cx.listener(
                        |workspace, _event, _window, cx| {
                            workspace.start_new_profile(cx);
                        },
                    )),
                    text_button("settings-empty-import-ssh-config", "Import SSH Config").on_click(
                        cx.listener(|workspace, _event, _window, cx| {
                            workspace.open_ssh_config_import(cx);
                        }),
                    ),
                ],
            )
            .into_any_element()
        } else if filtered_count == 0 && filter_active {
            empty_state("No matching items", vec![]).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .min_h_0()
                .children(list_rows)
                .into_any_element()
        };

        let detail = if self.settings.ssh_config_import_open {
            self.render_ssh_config_import_panel(window, cx)
        } else if self.settings.profile_editor.is_some() {
            self.render_profile_editor(compact_editor, cx)
        } else if total_count == 0 {
            div()
                .text_role(&theme, theme.typography.body)
                .text_color(theme.colors.text_muted)
                .child("Add a server to save its connection details.")
                .into_any_element()
        } else {
            div()
                .text_role(&theme, theme.typography.body)
                .text_color(theme.colors.text_muted)
                .child("Select a server or add a new one.")
                .into_any_element()
        };

        let compact_servers = window.viewport_size().width < px(COMPACT_SETTINGS_MAX_WIDTH);
        let show_detail = !compact_servers || self.settings.servers_detail_open;
        let show_list = !compact_servers || !show_detail;
        let list_bg = theme.colors.surface;
        let list = div()
            .when(compact_servers, |list| list.w_full().flex_1())
            .when(!compact_servers, |list| {
                list.w(px(460.0)).flex_none().border_r_1()
            })
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(list_bg)
            .border_color(theme.colors.border)
            .track_focus(&self.workspace_focus)
            .debug_selector(|| "settings-servers-list".into())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("settings-profile-filter")
                            .flex_1()
                            .min_w_0()
                            .on_click(cx.listener(|workspace, _event, window, cx| {
                                workspace.focus_profile_filter(window, cx);
                            }))
                            .child(self.render_text_input(
                                TextInputTarget::ProfileFilter,
                                "settings-profile-filter-input",
                                cx,
                            )),
                    )
                    .child(
                        icon_button("settings-new-profile", IconName::Plus, "Add Server")
                            .emphasis(true)
                            .on_click(cx.listener(|workspace, _event, _window, cx| {
                                workspace.start_new_profile(cx);
                            })),
                    )
                    .child(
                        text_button("settings-import-ssh-config", "Import SSH Config…").on_click(
                            cx.listener(|workspace, _event, _window, cx| {
                                workspace.open_ssh_config_import(cx);
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(4.0))
                    .child(
                        div()
                            .text_role(&theme, theme.typography.label)
                            .text_color(theme.colors.text_muted)
                            .child("Servers"),
                    )
                    .child(
                        div()
                            .text_role(&theme, theme.typography.mono)
                            .text_color(theme.colors.text_muted)
                            .child(if filter_active {
                                format!("{filtered_count} of {total_count}")
                            } else {
                                total_count.to_string()
                            }),
                    ),
            )
            .child(macsftp_ui::scroll_area(
                "settings-profile-list-scroll",
                div().flex().flex_col().gap(px(8.0)).pr_1().child(list_body),
                &self.settings.profile_list_scroll,
                &self.settings.profile_list_scrollbar,
                window,
                cx,
            ));
        let detail_pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(settings_canvas_bg(&theme))
            .debug_selector(|| "settings-servers-detail".into())
            .when(compact_servers, |pane| {
                pane.child(div().px(px(16.0)).pt(px(12.0)).flex().child(
                    text_button("settings-servers-back", "Back to Servers").on_click(cx.listener(
                        |workspace, _event, _window, cx| {
                            workspace.close_servers_detail(cx);
                        },
                    )),
                ))
            })
            .child(macsftp_ui::scroll_area(
                "settings-profile-editor-scroll",
                div().flex_none().w_full().p(px(24.0)).child(detail),
                &self.settings.editor_scroll,
                &self.settings.editor_scrollbar,
                window,
                cx,
            ));
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(show_list, |body| body.child(list))
            .when(show_detail, |body| body.child(detail_pane))
            .into_any_element()
    }

    pub(crate) fn render_profile_editor(
        &self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let Some(editor) = self.settings.profile_editor.as_ref() else {
            return div().into_any_element();
        };
        let theme = cx.theme().clone();
        let jump_candidates = cx
            .resources()
            .profiles
            .profiles()
            .iter()
            .filter(|profile| {
                Some(profile.id) != editor.profile_id
                    && matches!(&profile.route, ConnectionRoute::Direct)
            })
            .map(|profile| (profile.id, profile.name.clone()))
            .collect::<Vec<_>>();

        // One labeled control row. Side by side at normal widths; at compact
        // widths the label sits above the control so the value keeps the full
        // detail-pane width.
        let labeled_row = |label: &'static str, content: gpui_kit::AnyElement| {
            div()
                .flex()
                .when(compact, |row| row.flex_col().items_start().gap(px(6.0)))
                .when(!compact, |row| row.items_center().gap(px(12.0)))
                .px(px(16.0))
                .py(px(12.0))
                .child(
                    div()
                        .when(!compact, |el| el.w(px(124.0)).flex_none())
                        .text_role(&theme, theme.typography.body_medium)
                        .text_color(theme.colors.text)
                        .child(label),
                )
                .child(
                    div()
                        .min_w_0()
                        .when(compact, |el| el.w_full())
                        .when(!compact, |el| el.flex_1())
                        .child(content),
                )
        };

        let field_row = |label: &'static str,
                         field: ProfileEditorField,
                         state: &InputState,
                         placeholder: &'static str,
                         masked: bool,
                         focused: ProfileEditorField,
                         cx: &mut Context<Self>| {
            let input = if masked {
                text_field(
                    ("profile-editor-input", field as usize),
                    TextFieldModel {
                        state,
                        placeholder,
                        focused: focused == field,
                        masked,
                    },
                    cx,
                )
                .into_any_element()
            } else {
                plain_text_field(
                    ("profile-editor-input", field as usize),
                    editor
                        .inputs
                        .get(&field)
                        .expect("visible ordinary fields must have prepared component inputs"),
                    cx,
                )
                .into_any_element()
            };
            labeled_row(label, input)
                .id(("profile-editor-field", field as usize))
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focus_profile_editor_field(field, window, cx);
                }))
                .into_any_element()
        };

        let segment_button = |id: &'static str, label: &'static str, selected: bool| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded(px(6.0))
                .cursor_pointer()
                .text_role(
                    &theme,
                    if selected {
                        theme.typography.body_medium
                    } else {
                        theme.typography.body
                    },
                )
                .when(selected, |seg| {
                    seg.bg(theme.colors.elevated_surface)
                        .shadow(theme.shadow_chip())
                        .text_color(theme.colors.text)
                })
                .when(!selected, |seg| {
                    seg.text_color(theme.colors.text_muted)
                        .hover(|style| style.text_color(theme.colors.text))
                })
                .child(label)
        };

        let auth_toggle = |label: &'static str,
                           method: AuthMethodKind,
                           id: &'static str,
                           active: AuthMethodKind,
                           cx: &mut Context<Self>| {
            segment_button(id, label, active == method).on_click(cx.listener(
                move |workspace, _event, window, cx| {
                    if let Some(editor) = workspace.settings.profile_editor.as_mut() {
                        editor.set_auth_method(method);
                        cx.notify();
                    }
                    workspace.focus_profile_field(window, cx);
                },
            ))
        };

        let passphrase_policy_toggle =
            |label: &'static str,
             policy: PassphrasePolicy,
             id: &'static str,
             active: PassphrasePolicy,
             cx: &mut Context<Self>| {
                segment_button(id, label, active == policy).on_click(cx.listener(
                    move |workspace, _event, _window, cx| {
                        if let Some(editor) = workspace.settings.profile_editor.as_mut() {
                            editor.set_passphrase_policy(policy);
                            cx.notify();
                        }
                    },
                ))
            };

        let route_toggle = |label: &'static str,
                            route_kind: ProfileRouteKind,
                            id: &'static str,
                            active: ProfileRouteKind,
                            cx: &mut Context<Self>| {
            segment_button(id, label, active == route_kind).on_click(cx.listener(
                move |workspace, _event, window, cx| {
                    if let Some(editor) = workspace.settings.profile_editor.as_mut() {
                        editor.set_route_kind(route_kind);
                        cx.notify();
                    }
                    workspace.focus_profile_field(window, cx);
                },
            ))
        };

        let segmented_track = |items: Vec<gpui_kit::AnyElement>| {
            div()
                .flex()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_0p5()
                        .p_0p5()
                        .rounded(px(7.0))
                        .bg(theme.colors.element_active)
                        .border_1()
                        .border_color(theme.colors.border)
                        .children(items),
                )
                .into_any_element()
        };

        let focused = editor.focused_field;
        let auth_method = editor.auth_method;
        let title = if editor.is_new {
            "Add Server"
        } else {
            "Edit Server"
        };

        let mut form = div()
            .id("profile-editor")
            .key_context(crate::app_actions::PROFILE_EDITOR_CONTEXT)
            .on_action(cx.listener(
                |workspace, _: &crate::app_actions::FocusNextField, window, cx| {
                    workspace.cycle_profile_focus(false, window, cx);
                },
            ))
            .on_action(cx.listener(
                |workspace, _: &crate::app_actions::FocusPreviousField, window, cx| {
                    workspace.cycle_profile_focus(true, window, cx);
                },
            ))
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(Self::handle_profile_editor_key))
            .flex()
            .flex_col()
            .gap_4()
            .w_full()
            .max_w(px(640.0))
            .child(
                div()
                    .text_role(&theme, theme.typography.title)
                    .text_color(theme.colors.text)
                    .child(title),
            );

        if let Some(error) = &editor.error {
            form = form.child(
                div()
                    .px_3p5()
                    .py_2p5()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.colors.error)
                    .bg(theme.colors.elevated_surface)
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.error)
                    .child(error.clone()),
            );
        }

        // Section 1: Server Details
        let field_wrapper = |field: ProfileEditorField, cx: &mut Context<Self>| {
            div()
                .id(("profile-editor-field", field as usize))
                .on_click(cx.listener(move |workspace, _event, window, cx| {
                    workspace.focus_profile_editor_field(field, window, cx);
                }))
                .child(plain_text_field(
                    ("profile-editor-input", field as usize),
                    editor
                        .inputs
                        .get(&field)
                        .expect("visible ordinary fields must have prepared component inputs"),
                    cx,
                ))
        };
        let server_row = if compact {
            div()
                .flex()
                .flex_col()
                .child(field_row(
                    "Server Address",
                    ProfileEditorField::Host,
                    &editor.host,
                    ProfileEditorField::Host.placeholder(),
                    false,
                    focused,
                    cx,
                ))
                .child(settings_inset_divider(&theme))
                .child(field_row(
                    "Port",
                    ProfileEditorField::Port,
                    &editor.port,
                    ProfileEditorField::Port.placeholder(),
                    false,
                    focused,
                    cx,
                ))
                .into_any_element()
        } else {
            labeled_row(
                "Server & Port",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(field_wrapper(ProfileEditorField::Host, cx)),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .flex_none()
                            .child(field_wrapper(ProfileEditorField::Port, cx)),
                    )
                    .into_any_element(),
            )
            .into_any_element()
        };
        let server_details_card = settings_section_card(
            "Server Details",
            "",
            vec![
                field_row(
                    "Server Name",
                    ProfileEditorField::Name,
                    &editor.name,
                    ProfileEditorField::Name.placeholder(),
                    false,
                    focused,
                    cx,
                ),
                settings_inset_divider(&theme),
                server_row,
                settings_inset_divider(&theme),
                field_row(
                    "Username",
                    ProfileEditorField::Username,
                    &editor.username,
                    ProfileEditorField::Username.placeholder(),
                    false,
                    focused,
                    cx,
                ),
            ],
            &theme,
        );
        form = form.child(server_details_card);

        // Section 2: Authentication
        let mut auth_elements = vec![
            labeled_row(
                "Sign-In Method",
                segmented_track(vec![
                    auth_toggle(
                        "Password",
                        AuthMethodKind::Password,
                        "profile-auth-password",
                        auth_method,
                        cx,
                    )
                    .into_any_element(),
                    auth_toggle(
                        "Key File",
                        AuthMethodKind::PrivateKey,
                        "profile-auth-private-key",
                        auth_method,
                        cx,
                    )
                    .into_any_element(),
                    auth_toggle(
                        "Server Prompts",
                        AuthMethodKind::KeyboardInteractive,
                        "profile-auth-keyboard-interactive",
                        auth_method,
                        cx,
                    )
                    .into_any_element(),
                    auth_toggle(
                        "SSH Agent",
                        AuthMethodKind::SshAgent,
                        "profile-auth-agent",
                        auth_method,
                        cx,
                    )
                    .into_any_element(),
                ]),
            )
            .into_any_element(),
        ];

        match auth_method {
            AuthMethodKind::Password => {
                auth_elements.push(settings_inset_divider(&theme));
                auth_elements.push(field_row(
                    "Password",
                    ProfileEditorField::Password,
                    editor.password.as_input_state(),
                    if editor.secret_present_hint {
                        "leave blank to keep"
                    } else {
                        ""
                    },
                    true,
                    focused,
                    cx,
                ));
            }
            AuthMethodKind::PrivateKey => {
                let policy = editor.passphrase_policy;
                auth_elements.push(settings_inset_divider(&theme));
                auth_elements.push(field_row(
                    "Key File Path",
                    ProfileEditorField::KeyPath,
                    &editor.key_path,
                    ProfileEditorField::KeyPath.placeholder(),
                    false,
                    focused,
                    cx,
                ));
                auth_elements.push(settings_inset_divider(&theme));
                auth_elements.push(
                    labeled_row(
                        "Key Password",
                        segmented_track(vec![
                            passphrase_policy_toggle(
                                "No Password",
                                PassphrasePolicy::NoPassphrase,
                                "profile-pass-none",
                                policy,
                                cx,
                            )
                            .into_any_element(),
                            passphrase_policy_toggle(
                                "Ask Every Time",
                                PassphrasePolicy::AskEveryTime,
                                "profile-pass-ask",
                                policy,
                                cx,
                            )
                            .into_any_element(),
                            passphrase_policy_toggle(
                                "Remember",
                                PassphrasePolicy::Remember,
                                "profile-pass-remember",
                                policy,
                                cx,
                            )
                            .into_any_element(),
                        ]),
                    )
                    .into_any_element(),
                );
                if policy != PassphrasePolicy::NoPassphrase {
                    let placeholder = match (policy, editor.secret_present_hint) {
                        (PassphrasePolicy::Remember, true) => "leave blank to keep",
                        (PassphrasePolicy::AskEveryTime, _) => "not saved — enter it each time",
                        (PassphrasePolicy::Remember, false) => "",
                        (PassphrasePolicy::NoPassphrase, _) => "",
                    };
                    auth_elements.push(settings_inset_divider(&theme));
                    auth_elements.push(field_row(
                        "Passphrase",
                        ProfileEditorField::Passphrase,
                        editor.passphrase.as_input_state(),
                        placeholder,
                        true,
                        focused,
                        cx,
                    ));
                }
            }
            AuthMethodKind::KeyboardInteractive => {}
            AuthMethodKind::SshAgent => {
                auth_elements.push(settings_inset_divider(&theme));
                auth_elements.push(field_row(
                    "Agent Location",
                    ProfileEditorField::AgentSocket,
                    &editor.agent_socket,
                    ProfileEditorField::AgentSocket.placeholder(),
                    false,
                    focused,
                    cx,
                ));
            }
        }
        form = form.child(settings_section_card(
            "Authentication",
            "",
            auth_elements,
            &theme,
        ));

        let route_kind = editor.route_kind;
        let mut route_elements = vec![
            labeled_row(
                "Connection Method",
                segmented_track(vec![
                    route_toggle(
                        "Direct",
                        ProfileRouteKind::Direct,
                        "profile-route-direct",
                        route_kind,
                        cx,
                    )
                    .into_any_element(),
                    route_toggle(
                        "Via Another Server",
                        ProfileRouteKind::JumpHost,
                        "profile-route-jump",
                        route_kind,
                        cx,
                    )
                    .into_any_element(),
                    route_toggle(
                        "Run a Command",
                        ProfileRouteKind::ProxyCommand,
                        "profile-route-command",
                        route_kind,
                        cx,
                    )
                    .into_any_element(),
                ]),
            )
            .into_any_element(),
        ];

        match route_kind {
            ProfileRouteKind::Direct => {}
            ProfileRouteKind::ProxyCommand => {
                route_elements.push(settings_inset_divider(&theme));
                route_elements.push(field_row(
                    "Connection Command",
                    ProfileEditorField::ProxyCommand,
                    &editor.proxy_command,
                    ProfileEditorField::ProxyCommand.placeholder(),
                    false,
                    focused,
                    cx,
                ));
                route_elements.push(
                    div()
                        .flex()
                        .gap_3()
                        .px_4()
                        .pb_3()
                        .when(!compact, |row| {
                            row.child(div().w(px(124.0)).flex_none())
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_role(&theme, theme.typography.secondary)
                                .text_color(theme.colors.text_muted)
                                .child(
                                    "This command runs on your Mac. Never include passwords or other secrets.",
                                )
                                .child(div().child("%h: server address · %p: port · %r: username")),
                        )
                        .into_any_element(),
                );
            }
            ProfileRouteKind::JumpHost => {
                route_elements.push(settings_inset_divider(&theme));
                let mut choices = div().flex().flex_wrap().gap_1p5();
                for (profile_id, label) in &jump_candidates {
                    let profile_id = *profile_id;
                    let selected = editor.jump_profile_id == Some(profile_id);
                    choices = choices.child(
                        text_button(("jump-profile", profile_id.0), label.clone())
                            .primary(selected)
                            .on_click(cx.listener(move |workspace, _event, _window, cx| {
                                if let Some(editor) = workspace.settings.profile_editor.as_mut() {
                                    editor.set_jump_profile(profile_id);
                                    cx.notify();
                                }
                            })),
                    );
                }
                if jump_candidates.is_empty() {
                    choices = choices.child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.text_muted)
                            .child("First, add a server that uses Direct."),
                    );
                }
                route_elements.push(
                    labeled_row("Intermediate Server", choices.into_any_element())
                        .into_any_element(),
                );
            }
        }
        form = form.child(settings_section_card(
            "Connection Route",
            "",
            route_elements,
            &theme,
        ));

        let preferences_card = settings_section_card(
            "Preferences",
            "",
            vec![field_row(
                "Starting Folder",
                ProfileEditorField::DefaultRemotePath,
                &editor.default_remote_path,
                ProfileEditorField::DefaultRemotePath.placeholder(),
                false,
                focused,
                cx,
            )],
            &theme,
        );
        form = form.child(preferences_card);

        if editor.secret_present_hint {
            let note = match (editor.auth_method, editor.passphrase_policy) {
                (AuthMethodKind::PrivateKey, PassphrasePolicy::NoPassphrase) => {
                    "Saving removes the remembered key password from your Mac’s Keychain."
                }
                _ => {
                    "Sign-in details are stored in your Mac’s Keychain. Leave blank to keep existing values."
                }
            };
            form = form.child(
                div()
                    .px_1()
                    .text_role(&theme, theme.typography.secondary)
                    .text_color(theme.colors.text_muted)
                    .child(note),
            );
        }

        let mut actions = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2p5()
            .pt_1();
        if !editor.is_new {
            let profile_id = editor.profile_id;
            actions = actions.child(
                Button::new("settings-delete-profile")
                    .h(theme.sizes.button_height)
                    .px(theme.sizes.button_padding_x)
                    .rounded(theme.sizes.button_radius)
                    .border_1()
                    .border_color(theme.colors.border)
                    .bg(theme.colors.elevated_surface)
                    .text_role(&theme, theme.typography.control)
                    .text_color(theme.colors.error)
                    .hover(|style| style.bg(theme.colors.element_hover))
                    .active(|style| style.bg(theme.colors.element_active))
                    .focus_visible(|style| style.border_color(theme.colors.border_focused))
                    .accessibility_label("Delete…")
                    .on_click(cx.listener(move |workspace, _event, window, cx| {
                        if let Some(id) = profile_id {
                            workspace.request_delete_profile(id, window, cx);
                        } else if let Some(id) = workspace.settings.selected_profile_id {
                            workspace.request_delete_profile(id, window, cx);
                        }
                    }))
                    .child("Delete…"),
            );
        } else {
            actions = actions.child(div());
        }
        actions = actions.child(
            text_button("settings-save-profile", "Save")
                .primary(true)
                .on_click(cx.listener(|workspace, _event, _window, cx| {
                    workspace.save_profile_editor(cx);
                })),
        );
        form = form.child(actions);

        form.into_any_element()
    }
}

/// Canvas background for Settings content panes so grouped `elevated_surface`
/// cards stay distinct in both Light (`surface` `#f5f5f7` behind `#ffffff`)
/// and Dark (`background` `#1e1e1e` behind `#2c2c2e`).
fn settings_canvas_bg(theme: &Theme) -> gpui_kit::Hsla {
    match theme.appearance {
        Appearance::Light => theme.colors.surface,
        Appearance::Dark => theme.colors.background,
    }
}

/// Bridges a `Toggle` change (which carries the new pressed state, not an
/// event) back to a workspace method.
fn settings_toggle_handler(
    workspace: gpui_kit::WeakEntity<Workspace>,
    apply: fn(&mut Workspace, bool, &mut Context<Workspace>),
) -> impl Fn(bool, &ClickEvent, &mut Window, &mut App) + 'static {
    move |pressed, _event, _window, cx| {
        if workspace
            .update(cx, |workspace, cx| apply(workspace, pressed, cx))
            .is_err()
        {
            // Settings closed before the toggle fired.
        }
    }
}

/// Grouped macOS System Settings card: concise section heading above a crisp
/// elevated card container.
fn settings_section_card(
    title: &'static str,
    description: &'static str,
    children: Vec<gpui_kit::AnyElement>,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px_1()
                .child(
                    div()
                        .text_role(theme, theme.typography.heading)
                        .text_color(theme.colors.text)
                        .child(title),
                )
                .when(!description.is_empty(), |el| {
                    el.child(
                        div()
                            .text_role(theme, theme.typography.secondary)
                            .text_color(theme.colors.text_muted)
                            .child(description),
                    )
                }),
        )
        .child(
            div()
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.colors.border)
                .bg(theme.colors.elevated_surface)
                .overflow_hidden()
                .children(children),
        )
        .into_any_element()
}

/// Inset hairline divider matching macOS grouped settings lists.
fn settings_inset_divider(theme: &Theme) -> gpui_kit::AnyElement {
    div()
        .mx_4()
        .h(px(1.0))
        .bg(theme.colors.border)
        .opacity(0.65)
        .into_any_element()
}

/// Compact macOS-style window thumbnail for Auto / Light / Dark appearance.
/// Only the thumbnail itself carries the accent selection ring (matching
/// macOS System Settings), and traffic lights are drawn once on the top-left.
fn appearance_preview_thumbnail(
    appearance: AppearancePreference,
    selected: bool,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    let light_chrome = rgb(0xebebee);
    let light_bg = rgb(0xffffff);
    let light_bar = rgb(0xd1d1d6);
    let dark_chrome = rgb(0x323236);
    let dark_bg = rgb(0x1e1e20);
    let dark_bar = rgb(0x48484c);
    let accent = rgb(0x0a84ff);

    let traffic_lights = || {
        div()
            .flex()
            .items_center()
            .gap(px(2.5))
            .child(div().size(px(3.5)).rounded_full().bg(rgb(0xff5f57)))
            .child(div().size(px(3.5)).rounded_full().bg(rgb(0xfebc2e)))
            .child(div().size(px(3.5)).rounded_full().bg(rgb(0x28c840)))
    };

    let content = match appearance {
        AppearancePreference::Light => div()
            .flex()
            .flex_col()
            .size_full()
            .bg(light_bg)
            .child(
                div()
                    .h(px(10.0))
                    .px_1()
                    .flex()
                    .items_center()
                    .bg(light_chrome)
                    .child(traffic_lights()),
            )
            .child(
                div()
                    .flex_1()
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().w(px(22.0)).h(px(3.0)).rounded_full().bg(accent))
                    .child(div().w(px(36.0)).h(px(2.5)).rounded_full().bg(light_bar))
                    .child(div().w(px(28.0)).h(px(2.5)).rounded_full().bg(light_bar)),
            ),
        AppearancePreference::Dark => div()
            .flex()
            .flex_col()
            .size_full()
            .bg(dark_bg)
            .child(
                div()
                    .h(px(10.0))
                    .px_1()
                    .flex()
                    .items_center()
                    .bg(dark_chrome)
                    .child(traffic_lights()),
            )
            .child(
                div()
                    .flex_1()
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().w(px(22.0)).h(px(3.0)).rounded_full().bg(accent))
                    .child(div().w(px(36.0)).h(px(2.5)).rounded_full().bg(dark_bar))
                    .child(div().w(px(28.0)).h(px(2.5)).rounded_full().bg(dark_bar)),
            ),
        AppearancePreference::System => div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .h(px(10.0))
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .px_1()
                            .flex()
                            .items_center()
                            .bg(light_chrome)
                            .child(traffic_lights()),
                    )
                    .child(div().flex_1().h_full().bg(dark_chrome)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .p_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .bg(light_bg)
                            .child(div().w(px(16.0)).h(px(3.0)).rounded_full().bg(accent))
                            .child(div().w(px(22.0)).h(px(2.5)).rounded_full().bg(light_bar))
                            .child(div().w(px(18.0)).h(px(2.5)).rounded_full().bg(light_bar)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .p_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .bg(dark_bg)
                            .child(div().w(px(16.0)).h(px(3.0)).rounded_full().bg(accent))
                            .child(div().w(px(22.0)).h(px(2.5)).rounded_full().bg(dark_bar))
                            .child(div().w(px(18.0)).h(px(2.5)).rounded_full().bg(dark_bar)),
                    ),
            ),
    };

    div()
        .p(px(1.5))
        .rounded(px(8.0))
        .border_2()
        .border_color(if selected {
            theme.colors.accent
        } else {
            gpui_kit::transparent_black()
        })
        .child(
            div()
                .w(px(66.0))
                .h(px(42.0))
                .rounded(px(5.5))
                .border_1()
                .border_color(theme.colors.border)
                .overflow_hidden()
                .child(content),
        )
        .into_any_element()
}

fn server_tag(label: &'static str, theme: &Theme) -> gpui_kit::Div {
    let (foreground, background) = server_tag_colors(label, theme.appearance);
    div()
        .px(px(5.0))
        .rounded(px(4.0))
        .bg(background)
        .text_role(theme, theme.typography.label)
        .text_color(foreground)
        .child(label)
}

fn server_tag_colors(label: &str, appearance: Appearance) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    let dark = appearance == Appearance::Dark;
    match label {
        "Jump Host" if dark => (rgb(0xbfdbfe).into(), rgb(0x1e3a5f).into()),
        "Jump Host" => (rgb(0x1e3a8a).into(), rgb(0xdbe7fe).into()),
        "ProxyCommand" if dark => (rgb(0xe9d5ff).into(), rgb(0x3b2760).into()),
        "ProxyCommand" => (rgb(0x6b21a8).into(), rgb(0xf3e8ff).into()),
        "SSH" if dark => (rgb(0x99f6e4).into(), rgb(0x134e4a).into()),
        "SSH" => (rgb(0x115e59).into(), rgb(0xd5f5f0).into()),
        "Tailscale" if dark => (rgb(0xfecdd3).into(), rgb(0x4c1d2a).into()),
        "Tailscale" => (rgb(0x9f1239).into(), rgb(0xffe4ea).into()),
        _ if dark => (rgb(0xd5d8de).into(), rgb(0x2a2d33).into()),
        _ => (rgb(0x3d4450).into(), rgb(0xeceef1).into()),
    }
}

/// A settings row pairing a label and optional description on the left with an
/// action control on the right.
fn settings_page_shell(focus: &gpui_kit::FocusHandle, content: gpui_kit::Div) -> gpui_kit::Div {
    div()
        .flex_none()
        .w_full()
        .p(px(24.0))
        .track_focus(focus)
        .child(content)
}

fn settings_row_shell(
    title: &'static str,
    description: Option<&'static str>,
    trailing: impl IntoElement,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .min_w_0()
                .child(
                    div()
                        .text_role(theme, theme.typography.body_medium)
                        .text_color(theme.colors.text)
                        .child(title),
                )
                .when_some(description, |col, desc| {
                    col.child(
                        div()
                            .text_role(theme, theme.typography.secondary)
                            .text_color(theme.colors.text_muted)
                            .child(desc),
                    )
                }),
        )
        .child(trailing)
        .into_any_element()
}

fn settings_action_row(
    title: &'static str,
    description: Option<&'static str>,
    action: gpui_kit::AnyElement,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    settings_row_shell(title, description, action, theme)
}

/// A settings row with a label, optional explanation, and a controlled
/// native-style switch. The Base `Toggle` owns focus, Enter/Space activation
/// and the toggled accessibility state; this helper owns the macOS-like track.
fn settings_switch_row(
    id: &'static str,
    title: &'static str,
    description: Option<&'static str>,
    pressed: bool,
    on_change: impl Fn(bool, &ClickEvent, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    let colors = &theme.colors;
    let track = if pressed {
        colors.accent
    } else {
        colors.text_disabled
    };
    let toggle = Toggle::new(id)
        .pressed(pressed)
        .accessibility_label(title)
        .w(px(34.0))
        .h(px(20.0))
        .flex_none()
        .p(px(2.0))
        .rounded_full()
        .bg(track)
        .when(pressed, |toggle| toggle.justify_end())
        .when(!pressed, |toggle| toggle.justify_start())
        .hover(|style| style.opacity(0.9))
        .focus_visible(|style| style.border_1().border_color(colors.border_focused))
        .on_change(on_change)
        .child(
            div()
                .size(px(16.0))
                .flex_none()
                .rounded_full()
                .bg(colors.switch_knob),
        );

    settings_row_shell(title, description, toggle, theme)
}

impl crate::workspace::Workspace {
    fn render_ssh_config_import_panel(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        let loading = self.settings.ssh_config.loading;
        let error = self.settings.ssh_config.error.clone();
        let entries = self.settings.ssh_config.entries.clone();
        let selected_count = entries
            .iter()
            .filter(|entry| {
                self.settings
                    .ssh_config_selected_aliases
                    .contains(&entry.alias)
            })
            .count();

        let body: gpui_kit::AnyElement = if loading {
            div()
                .py_4()
                .text_role(&theme, theme.typography.secondary)
                .text_color(theme.colors.text_muted)
                .child("Reading ~/.ssh/config…")
                .into_any_element()
        } else if let Some(error) = error {
            div()
                .py_4()
                .text_role(&theme, theme.typography.secondary)
                .text_color(theme.colors.error)
                .child(error)
                .into_any_element()
        } else if entries.is_empty() {
            empty_state(
                "No concrete Host entries found in ~/.ssh/config",
                vec![
                    text_button("settings-ssh-import-reload-empty", "Reload").on_click(
                        cx.listener(|workspace, _event, _window, cx| {
                            workspace.load_settings_ssh_config(cx);
                        }),
                    ),
                ],
            )
            .into_any_element()
        } else {
            let rows = entries.iter().enumerate().map(|(index, entry)| {
                let alias = entry.alias.clone();
                let edit_alias = entry.alias.clone();
                let selected = self
                    .settings
                    .ssh_config_selected_aliases
                    .contains(&entry.alias);
                let endpoint = entry.endpoint_label();
                let auth_label = match entry.suggested_auth_kind() {
                    macsftp_core::AuthMethodKind::PrivateKey => "Private Key",
                    macsftp_core::AuthMethodKind::SshAgent => "SSH Agent",
                    macsftp_core::AuthMethodKind::Password => "Password",
                    macsftp_core::AuthMethodKind::KeyboardInteractive => "Keyboard Interactive",
                };
                div()
                    .id(("settings-ssh-import-row", index))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_l_2()
                    .border_color(if selected {
                        theme.colors.accent
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .rounded(theme.sizes.button_radius)
                    .bg(if selected {
                        theme.colors.element_selected
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(theme.colors.element_hover))
                    })
                    .child(
                        div()
                            .id(("settings-ssh-import-toggle", index))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .flex_1()
                            .cursor_pointer()
                            .on_click(cx.listener(move |workspace, _event, _window, cx| {
                                workspace.toggle_ssh_config_import_alias(&alias, cx);
                            }))
                            .child(
                                div()
                                    .size(px(16.0))
                                    .flex_none()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if selected {
                                        theme.colors.accent
                                    } else {
                                        theme.colors.border
                                    })
                                    .bg(if selected {
                                        theme.colors.accent
                                    } else {
                                        theme.input_background(false)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(selected, |indicator| {
                                        indicator.child(
                                            div()
                                                .size(px(6.0))
                                                .rounded_full()
                                                .bg(theme.colors.switch_knob),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_role(&theme, theme.typography.body_medium)
                                            .text_color(theme.colors.text)
                                            .child(entry.alias.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_role(&theme, theme.typography.secondary)
                                            .text_color(theme.colors.text_muted)
                                            .child(format!("{endpoint} · {auth_label}")),
                                    ),
                            ),
                    )
                    .child(
                        text_button(("settings-ssh-import-edit", index), "Edit…").on_click(
                            cx.listener(move |workspace, _event, _window, cx| {
                                workspace.import_ssh_config_entry_into_editor(&edit_alias, cx);
                            }),
                        ),
                    )
            });

            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .min_h_0()
                .flex_1()
                .child(macsftp_ui::scroll_area(
                    "settings-ssh-import-scroll",
                    div().flex().flex_col().gap_1().pr_1().children(rows),
                    &self.settings.ssh_config_import_scroll,
                    &self.settings.ssh_config_import_scrollbar,
                    window,
                    cx,
                ))
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .h_full()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_role(&theme, theme.typography.heading)
                            .text_color(theme.colors.text)
                            .child("Import from ~/.ssh/config"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                text_button("settings-ssh-import-reload", "Reload").on_click(
                                    cx.listener(|workspace, _event, _window, cx| {
                                        workspace.load_settings_ssh_config(cx);
                                    }),
                                ),
                            )
                            .child(
                                text_button("settings-ssh-import-cancel", "Cancel").on_click(
                                    cx.listener(|workspace, _event, _window, cx| {
                                        workspace.close_ssh_config_import(cx);
                                    }),
                                ),
                            ),
                    ),
            )
            .when_some(
                self.settings.ssh_config_import_error.clone(),
                |col, error| {
                    col.child(
                        div()
                            .text_role(&theme, theme.typography.secondary)
                            .text_color(theme.colors.error)
                            .child(error),
                    )
                },
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.colors.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                text_button("settings-ssh-import-select-all", "Select All")
                                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                                        workspace.settings.ssh_config_selected_aliases = workspace
                                            .settings
                                            .ssh_config
                                            .entries
                                            .iter()
                                            .map(|entry| entry.alias.clone())
                                            .collect();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                text_button("settings-ssh-import-select-none", "Select None")
                                    .on_click(cx.listener(|workspace, _event, _window, cx| {
                                        workspace.settings.ssh_config_selected_aliases.clear();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        text_button(
                            "settings-ssh-import-confirm",
                            if selected_count > 0 {
                                format!("Import Selected ({selected_count})")
                            } else {
                                "Import Selected".to_string()
                            },
                        )
                        .primary(selected_count > 0)
                        .when(selected_count > 0, |button| {
                            button.on_click(cx.listener(|workspace, _event, _window, cx| {
                                workspace.import_selected_ssh_config_hosts(cx);
                            }))
                        }),
                    ),
            )
            .into_any_element()
    }

    fn focus_profile_editor_field(
        &mut self,
        field: ProfileEditorField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.profile_filter_focused = false;
        if let Some(editor) = self.settings.profile_editor.as_mut() {
            editor.focused_field = field;
        }
        if let Some(input) = self
            .settings
            .profile_editor
            .as_ref()
            .and_then(|editor| editor.inputs.get(&field))
        {
            input.focus(window, cx);
        } else {
            window.focus(&self.modal_focus, cx);
        }
        cx.notify();
    }
}
