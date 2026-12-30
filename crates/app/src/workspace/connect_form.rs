use std::ops::{Deref, DerefMut};

use gpui_kit::base::input::InputEvent;
use gpui_kit::{App, Context, KeyDownEvent, SharedString, Window};
use macsftp_core::{
    AuthCredential, AuthMethod, AuthMethodKind, ConnectionProfile, ConnectionSettings, ProfileId,
    ResolvedConnectionRoute, TabId,
};
use macsftp_storage::ProfileMutationError;
use macsftp_ui::{InputKeyResult, InputState, PlainInput};
use tracing::warn;

use crate::resources::ActiveResources;
use crate::workspace::connection_fields::{
    ConnectionFieldKind, ConnectionFields, step_field_focus,
};
use crate::workspace::profiles::profile_matches_filter;

/// One field of the connect form, in Tab-cycle order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ConnectField {
    Host,
    Port,
    Username,
    Password,
    KeyPath,
    Passphrase,
    AgentSocket,
    ProfileFilter,
}

impl ConnectField {
    pub(crate) const fn as_connection_field(self) -> Option<ConnectionFieldKind> {
        match self {
            Self::Host => Some(ConnectionFieldKind::Host),
            Self::Port => Some(ConnectionFieldKind::Port),
            Self::Username => Some(ConnectionFieldKind::Username),
            Self::Password => Some(ConnectionFieldKind::Password),
            Self::KeyPath => Some(ConnectionFieldKind::KeyPath),
            Self::Passphrase => Some(ConnectionFieldKind::Passphrase),
            Self::AgentSocket => Some(ConnectionFieldKind::AgentSocket),
            Self::ProfileFilter => None,
        }
    }

    pub(crate) fn placeholder(self) -> &'static str {
        match self.as_connection_field() {
            Some(kind) => kind.placeholder(),
            None => "Filter servers…",
        }
    }
}

/// Read-only route summary for the connect form.
pub(crate) struct ConnectRouteDisplay {
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
    pub(crate) proxy_warning: bool,
}

/// Connect form state. Secrets live in the input fields only while the
/// form is open; submitting moves them into a zeroized
/// `ConnectionSettings` and drops the form.
pub(crate) struct ConnectForm {
    /// Tab this connect sheet was opened for. Captured on open so submitting
    /// never targets another tab if the original tab closed or focus shifted.
    pub(crate) target_tab_id: Option<TabId>,
    pub(crate) inputs: std::collections::HashMap<ConnectField, PlainInput>,
    pub(crate) fields: ConnectionFields,
    pub(crate) route: ResolvedConnectionRoute,
    pub(crate) focused_field: ConnectField,
    pub(crate) error: Option<SharedString>,
    /// Profile this form was prefilled from, if any. Carried into the connect
    /// command so the tab and the saved profile stay linked.
    pub(crate) source_profile_id: Option<ProfileId>,
    /// Whether the inline profile picker panel is expanded.
    pub(crate) profile_picker_open: bool,
    /// Filter text for the inline profile picker list.
    pub(crate) profile_picker_filter: InputState,
    /// Whether the inline `~/.ssh/config` host picker is expanded.
    pub(crate) ssh_config_picker_open: bool,
    /// Cached `~/.ssh/config` entries for the Connect form picker.
    pub(crate) ssh_config: crate::workspace::view_state::SshConfigPickerState,
    /// Whether the inline Tailscale device picker is expanded.
    pub(crate) tailscale_picker_open: bool,
    /// Cached online tailnet devices for the Connect form picker.
    pub(crate) tailscale: crate::workspace::view_state::TailscalePickerState,
    /// Whether the password field currently shows characters instead of
    /// bullets. Deliberately per-form: a fresh form always starts masked.
    pub(crate) show_password: bool,
    /// Whether the key passphrase field currently shows characters.
    pub(crate) show_passphrase: bool,
    /// Generation counter guarding async Keychain credential prefill.
    pub(crate) credential_load_generation: u64,
}

impl Deref for ConnectForm {
    type Target = ConnectionFields;

    fn deref(&self) -> &Self::Target {
        &self.fields
    }
}

impl DerefMut for ConnectForm {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.fields
    }
}

impl ConnectForm {
    pub(crate) fn empty() -> Self {
        Self {
            target_tab_id: None,
            inputs: std::collections::HashMap::new(),
            fields: ConnectionFields::empty(),
            route: ResolvedConnectionRoute::Direct,
            focused_field: ConnectField::Host,
            error: None,
            source_profile_id: None,
            profile_picker_open: false,
            profile_picker_filter: InputState::new(),
            ssh_config_picker_open: false,
            ssh_config: crate::workspace::view_state::SshConfigPickerState::default(),
            tailscale_picker_open: false,
            tailscale: crate::workspace::view_state::TailscalePickerState::default(),
            show_password: false,
            show_passphrase: false,
            credential_load_generation: 0,
        }
    }

    /// Label for the profile picker trigger: selected profile name, or manual entry.
    pub(crate) fn profile_trigger_label(&self, profiles: &[ConnectionProfile]) -> String {
        if let Some(id) = self.source_profile_id
            && let Some(profile) = profiles.iter().find(|profile| profile.id == id)
        {
            return profile.name.clone();
        }
        "Enter Details".into()
    }

    pub(crate) fn prefilled(settings: &ConnectionSettings) -> Self {
        let mut form = Self::empty();
        form.fields.prefill_from_settings(settings);
        form.route = settings.route.clone();
        // Secrets are deliberately not prefilled.
        form
    }

    /// Prefill the non-secret fields from a saved profile. The secret
    /// itself is restored separately by `use_profile`, which reads it
    /// back from the Keychain (architecture §11).
    pub(crate) fn from_profile(profile: &ConnectionProfile) -> Self {
        let mut form = Self::empty();
        form.fields.prefill_from_profile(profile);
        form.source_profile_id = Some(profile.id);
        form
    }

    /// Read-only route shown on the connect form. Saved profiles keep the
    /// jump-host identity; a resolved jump only appears after credentials load.
    pub(crate) fn route_display(
        &self,
        profiles: &[ConnectionProfile],
    ) -> Option<ConnectRouteDisplay> {
        if let Some(profile_id) = self.source_profile_id
            && let Some(profile) = profiles.iter().find(|profile| profile.id == profile_id)
        {
            return match &profile.route {
                macsftp_core::ConnectionRoute::Direct => None,
                macsftp_core::ConnectionRoute::JumpHost { profile_id } => {
                    let via = profiles
                        .iter()
                        .find(|profile| profile.id == *profile_id)
                        .map(|profile| profile.name.clone())
                        .unwrap_or_else(|| "another server".to_string());
                    Some(ConnectRouteDisplay {
                        label: format!("Jump Host · {via}"),
                        detail: None,
                        proxy_warning: false,
                    })
                }
                macsftp_core::ConnectionRoute::ProxyCommand { command } => {
                    Some(ConnectRouteDisplay {
                        label: "ProxyCommand".to_string(),
                        detail: Some(command.clone()),
                        proxy_warning: true,
                    })
                }
            };
        }
        match &self.route {
            ResolvedConnectionRoute::Direct => None,
            ResolvedConnectionRoute::JumpHost { settings } => Some(ConnectRouteDisplay {
                label: format!(
                    "Jump Host · {}@{}:{}",
                    settings.username, settings.host, settings.port
                ),
                detail: None,
                proxy_warning: false,
            }),
            ResolvedConnectionRoute::ProxyCommand { command } => Some(ConnectRouteDisplay {
                label: "ProxyCommand".to_string(),
                detail: Some(command.clone()),
                proxy_warning: true,
            }),
        }
    }

    pub(crate) fn field_order(&self) -> &'static [ConnectField] {
        match self.auth_method {
            AuthMethodKind::Password => &[
                ConnectField::Host,
                ConnectField::Port,
                ConnectField::Username,
                ConnectField::Password,
            ],
            AuthMethodKind::PrivateKey => &[
                ConnectField::Host,
                ConnectField::Port,
                ConnectField::Username,
                ConnectField::KeyPath,
                ConnectField::Passphrase,
            ],
            AuthMethodKind::KeyboardInteractive => &[
                ConnectField::Host,
                ConnectField::Port,
                ConnectField::Username,
            ],
            AuthMethodKind::SshAgent => &[
                ConnectField::Host,
                ConnectField::Port,
                ConnectField::Username,
                ConnectField::AgentSocket,
            ],
        }
    }

    pub(crate) fn field_state_mut(&mut self, field: ConnectField) -> &mut InputState {
        match field.as_connection_field() {
            Some(kind) => self.fields.field_state_mut(kind),
            None => &mut self.profile_picker_filter,
        }
    }

    pub(crate) fn cycle_focus(&mut self, backwards: bool) {
        self.focused_field = step_field_focus(self.field_order(), self.focused_field, backwards);
    }

    pub(crate) fn set_auth_method(&mut self, method: AuthMethodKind) {
        if self.auth_method != method {
            if self.source_profile_id.is_some() {
                self.detach_from_profile();
            }
            self.auth_method = method;
            // A secret for a method the user just left stops living in the
            // form, and a reveal never survives the switch: coming back to
            // Password has to ask before it shows the characters again.
            self.fields.clear_inactive_secrets(method);
            match method {
                AuthMethodKind::Password => self.show_passphrase = false,
                AuthMethodKind::PrivateKey => self.show_password = false,
                AuthMethodKind::KeyboardInteractive | AuthMethodKind::SshAgent => {
                    self.show_password = false;
                    self.show_passphrase = false;
                }
            }
            if !self.field_order().contains(&self.focused_field) {
                self.focused_field = match method {
                    AuthMethodKind::Password => ConnectField::Password,
                    AuthMethodKind::PrivateKey => ConnectField::KeyPath,
                    AuthMethodKind::KeyboardInteractive | AuthMethodKind::SshAgent => {
                        ConnectField::Username
                    }
                };
            }
        }
    }

    /// Validate and build the settings. Returns `Err` with a short,
    /// user-facing message.
    pub(crate) fn build_settings(&self) -> Result<ConnectionSettings, SharedString> {
        let endpoint = self.fields.validate_endpoint()?;
        let auth = self.fields.build_auth_credential()?;

        Ok(ConnectionSettings {
            host: endpoint.host,
            port: endpoint.port,
            username: endpoint.username,
            auth,
            route: self.route.clone(),
        })
    }

    /// Whether auto-connect (e.g. open recent with a profile) has credentials.
    /// Password auth requires a non-empty password so a missing Keychain secret
    /// does not auto-connect with `""`. Private-key auth only requires a key
    /// path; an empty passphrase is valid.
    pub(crate) fn can_auto_connect(&self) -> bool {
        if self.build_settings().is_err() {
            return false;
        }
        match self.auth_method {
            AuthMethodKind::Password => !self.password.value().is_empty(),
            AuthMethodKind::PrivateKey => true,
            AuthMethodKind::KeyboardInteractive | AuthMethodKind::SshAgent => true,
        }
    }

    /// Detach the form from its source profile when an edit changes the
    /// connection destination or credentials. The Keychain secret restored
    /// for the profile must never travel to a different host or username,
    /// and the tab must not claim the saved profile's identity.
    pub(crate) fn detach_from_profile(&mut self) {
        self.source_profile_id = None;
        self.fields.clear_secrets();
    }

    /// Detach from the selected profile and clear secret fields for manual
    /// editing. Host/port/username/key_path and auth method stay so the user
    /// can tweak without retyping connection metadata.
    pub(crate) fn switch_to_manual_entry(&mut self) {
        self.detach_from_profile();
        self.route = ResolvedConnectionRoute::Direct;
        self.profile_picker_open = false;
        self.ssh_config_picker_open = false;
        self.tailscale_picker_open = false;
        self.profile_picker_filter = InputState::new();
    }

    /// Close the profile picker and clear its filter (Esc / after Manual).
    pub(crate) fn close_profile_picker(&mut self) {
        self.profile_picker_open = false;
        self.ssh_config_picker_open = false;
        self.tailscale_picker_open = false;
        self.profile_picker_filter = InputState::new();
    }
}

impl crate::workspace::Workspace {
    pub(crate) fn prepare_connect_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profile_picker_is_top = self.top_overlay(cx)
            == Some(crate::workspace::modals::OverlayKind::ConnectProfilePicker);
        let Some(form) = self.connect_form_ui.form.as_mut() else {
            return;
        };
        let fresh = form.inputs.is_empty();
        let mut fields = form.field_order().to_vec();
        if form.profile_picker_open {
            fields.push(ConnectField::ProfileFilter);
        }
        for field in fields {
            if matches!(field, ConnectField::Password | ConnectField::Passphrase) {
                continue;
            }
            let value = form.field_state_mut(field).value().to_string();
            let input = form.inputs.entry(field).or_insert_with(|| {
                PlainInput::new(
                    &value,
                    field.placeholder(),
                    window,
                    cx,
                    move |workspace, input, event, window, cx| {
                        let Some(form) = workspace.connect_form_ui.form.as_mut() else {
                            return;
                        };
                        if form
                            .inputs
                            .get(&field)
                            .is_none_or(|binding| binding.state() != input)
                        {
                            return;
                        }
                        match event {
                            InputEvent::Change => {
                                form.field_state_mut(field)
                                    .set_value(input.read(cx).value().to_string());
                                form.error = None;
                                if field != ConnectField::ProfileFilter {
                                    form.focused_field = field;
                                }

                                if let Some(profile_id) = form.source_profile_id {
                                    let target_diverged = if let Some(profile) =
                                        cx.resources().profiles.find_profile(profile_id)
                                    {
                                        match field {
                                            ConnectField::Host => {
                                                form.host.value().trim() != profile.host
                                            }
                                            ConnectField::Port => {
                                                form.port.value().trim() != profile.port.to_string()
                                            }
                                            ConnectField::Username => {
                                                form.username.value().trim() != profile.username
                                            }
                                            ConnectField::KeyPath => match &profile.auth {
                                                AuthMethod::PrivateKey { key_path, .. } => {
                                                    form.key_path.value().trim() != key_path.as_str()
                                                }
                                                _ => true,
                                            },
                                            _ => false,
                                        }
                                    } else {
                                        true
                                    };
                                    if target_diverged {
                                        form.detach_from_profile();
                                        workspace.show_status(
                                            "Saved credentials cleared because connection details were changed."
                                                .into(),cx);
                                    }
                                }
                            }
                            InputEvent::Focus
                                if field != ConnectField::ProfileFilter
                                    && form
                                        .inputs
                                        .get(&field)
                                        .is_some_and(|binding| binding.is_focused(window, cx)) =>
                            {
                                form.focused_field = field
                            }
                            InputEvent::PressEnter {
                                secondary: false,
                                shift: false,
                            } => {
                                if form.tailscale_picker_open {
                                    return;
                                }
                                if field == ConnectField::ProfileFilter {
                                    let first_id = workspace
                                        .filtered_connect_profiles(cx)
                                        .first()
                                        .map(|profile| profile.id);
                                    if let Some(profile_id) = first_id {
                                        workspace.select_connect_profile(profile_id, cx);
                                    }
                                } else {
                                    workspace.submit_connect_form(window, cx);
                                }
                            }
                            _ => {}
                        }
                        cx.notify();
                    },
                )
            });
            input.sync(&value, window, cx);
        }
        if fresh || self.connect_form_ui.focus.is_focused(window) {
            let field = if profile_picker_is_top {
                ConnectField::ProfileFilter
            } else {
                form.focused_field
            };
            if let Some(input) = form.inputs.get(&field) {
                input.focus(window, cx);
            }
        }
    }

    pub(crate) fn cycle_connect_focus(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self.connect_form_ui.form.as_mut() else {
            return;
        };
        if form.tailscale_picker_open {
            let on_rows = self
                .connect_form_ui
                .tailscale_picker_rows_focus
                .is_focused(window);
            let target_rows = !form.tailscale.entries.is_empty() && !on_rows;
            if target_rows {
                window.focus(&self.connect_form_ui.tailscale_picker_rows_focus, cx);
            } else {
                window.focus(&self.connect_form_ui.tailscale_picker_trigger_focus, cx);
            }
            cx.notify();
            return;
        }
        if let Some((&field, _)) = form.inputs.iter().find(|(field, input)| {
            **field != ConnectField::ProfileFilter && input.is_focused(window, cx)
        }) {
            form.focused_field = field;
        }
        form.cycle_focus(backwards);
        self.focus_connect_field(window, cx);
        cx.notify();
    }

    pub(crate) fn move_tailscale_picker_selection(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self.connect_form_ui.form.as_mut() else {
            return;
        };
        let count = form.tailscale.entries.len();
        if count == 0 {
            return;
        }
        let selected = form.tailscale.selected_index as isize + delta;
        form.tailscale.selected_index = selected.rem_euclid(count as isize) as usize;
        window.focus(&self.connect_form_ui.tailscale_picker_rows_focus, cx);
        cx.notify();
    }

    pub(crate) fn focus_connect_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.connect_form_ui.form.as_ref() else {
            return;
        };
        if let Some(input) = form.inputs.get(&form.focused_field) {
            input.focus(window, cx);
        } else {
            window.focus(&self.connect_form_ui.focus, cx);
        }
    }

    /// Open the connect form for `target_tab_id`, prefilling any cached
    /// session credentials or restored non-secret connection metadata.
    pub(crate) fn open_connect_form_for_tab(
        &mut self,
        target_tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.state.find_tab(target_tab_id) else {
            return;
        };
        let remote = tab.remote();
        let cached_settings = remote.and_then(|remote| remote.connection_settings.clone());
        let restored_target = remote.and_then(|remote| remote.restored_target.clone());
        let mut form = if let Some(settings) = cached_settings {
            Some(ConnectForm::prefilled(&settings))
        } else if let Some(restored) = restored_target {
            // Prefer live profile if still present.
            if let Some(profile_id) = restored.profile_id
                && let Some(profile) = cx.resources().profiles.find_profile(profile_id)
            {
                Some(ConnectForm::from_profile(profile))
            } else {
                let mut form = ConnectForm::empty();
                form.host = InputState::with_value(restored.host.clone());
                form.port = InputState::with_value(restored.port.to_string());
                form.username = InputState::with_value(restored.username.clone());
                form.source_profile_id = restored.profile_id;
                Some(form)
            }
        } else {
            None
        }
        .unwrap_or_else(ConnectForm::empty);
        form.target_tab_id = Some(target_tab_id);
        self.connect_form_ui.form = Some(form);
        window.focus(&self.connect_form_ui.focus, cx);
        cx.notify();
    }

    /// Open the connect form for the focused pane's active tab.
    pub(crate) fn open_connect_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target_tab_id) = self.state.pane(self.state.focused_slot).active_tab_id() else {
            return;
        };
        self.open_connect_form_for_tab(target_tab_id, window, cx);
    }

    pub(crate) fn close_connect_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_form_ui.form = None;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn submit_connect_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.connect_form_ui.form else {
            return;
        };
        let Some(target_tab_id) = form.target_tab_id else {
            self.connect_form_ui.form = None;
            self.restore_focus_after_modal(window, cx);
            cx.notify();
            return;
        };
        if self.state.find_tab(target_tab_id).is_none() {
            self.connect_form_ui.form = None;
            self.show_status("The target tab was closed.".into(), cx);
            self.restore_focus_after_modal(window, cx);
            cx.notify();
            return;
        }
        match form.build_settings() {
            Ok(settings) => {
                let profile_id = form.source_profile_id.filter(|&id| {
                    if let Some(profile) = cx.resources().profiles.find_profile(id) {
                        profile.host == settings.host
                            && profile.port == settings.port
                            && profile.username == settings.username
                    } else {
                        false
                    }
                });
                self.connect_form_ui.form = None;
                self.restore_focus_after_modal(window, cx);
                self.connect_tab_with(target_tab_id, settings, profile_id, window, cx);
            }
            Err(message) => {
                form.error = Some(message);
                cx.notify();
            }
        }
    }

    /// Prefill the form from a saved profile immediately, then read any
    /// Keychain secret on the background executor so the GPUI main thread
    /// never blocks on `SecItemCopyMatching` (architecture §11).
    pub(crate) fn use_profile(&mut self, profile_id: ProfileId, cx: &mut Context<Self>) {
        let Some((target_tab_id, load_gen)) = self.prepare_profile_form(profile_id, cx) else {
            return;
        };
        let loader = cx.resources().profiles.credential_loader();
        let load_task = cx
            .background_executor()
            .spawn(async move { loader.load_connection_settings(profile_id) });
        cx.spawn(async move |workspace, cx| {
            let result = load_task.await;
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                workspace.apply_profile_credentials_result(
                    profile_id,
                    target_tab_id,
                    load_gen,
                    result,
                    cx,
                );
            }) {
                warn!(%error, "workspace closed before profile credential load completed");
            }
        })
        .detach();
    }

    /// Prefill a saved profile for a recent connection and auto-connect once
    /// Keychain credentials finish loading on the background executor.
    pub(crate) fn use_profile_and_auto_connect(
        &mut self,
        profile_id: ProfileId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target_tab_id, load_gen)) = self.prepare_profile_form(profile_id, cx) else {
            return;
        };
        let loader = cx.resources().profiles.credential_loader();
        let load_task = cx
            .background_executor()
            .spawn(async move { loader.load_connection_settings(profile_id) });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = load_task.await;
            if let Err(error) = workspace.update_in(cx, |workspace, window, cx| {
                if !workspace.apply_profile_credentials_result(
                    profile_id,
                    target_tab_id,
                    load_gen,
                    result,
                    cx,
                ) {
                    return;
                }
                if workspace
                    .connect_form_ui
                    .form
                    .as_ref()
                    .is_some_and(|form| form.can_auto_connect())
                {
                    workspace.submit_connect_form(window, cx);
                } else {
                    window.focus(&workspace.connect_form_ui.focus, cx);
                    cx.notify();
                }
            }) {
                warn!(%error, "workspace closed before recent profile credential load completed");
            }
        })
        .detach();
    }

    fn prepare_profile_form(
        &mut self,
        profile_id: ProfileId,
        cx: &mut Context<Self>,
    ) -> Option<(Option<TabId>, u64)> {
        let profile = cx.resources().profiles.find_profile(profile_id).cloned()?;
        let target_tab_id = self
            .connect_form_ui
            .form
            .as_ref()
            .and_then(|existing| existing.target_tab_id)
            .or_else(|| self.state.pane(self.state.focused_slot).active_tab_id());
        let mut form = ConnectForm::from_profile(&profile);
        form.target_tab_id = target_tab_id;
        // Bump generation across re-selections so stale async reads never land.
        static NEXT_CREDENTIAL_LOAD_GEN: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let load_gen = NEXT_CREDENTIAL_LOAD_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        form.credential_load_generation = load_gen;
        // from_profile starts from empty() which already closes the picker;
        // set explicitly so callers that mutate flags before assignment stay correct.
        form.profile_picker_open = false;
        self.connect_form_ui.form = Some(form);
        cx.notify();
        Some((target_tab_id, load_gen))
    }

    fn apply_profile_credentials_result(
        &mut self,
        profile_id: ProfileId,
        target_tab_id: Option<TabId>,
        load_gen: u64,
        result: Result<ConnectionSettings, ProfileMutationError>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(form) = self.connect_form_ui.form.as_mut() else {
            return false;
        };
        if form.target_tab_id != target_tab_id
            || form.source_profile_id != Some(profile_id)
            || form.credential_load_generation != load_gen
        {
            return false;
        }
        match result {
            Ok(settings) => {
                form.route = settings.route.clone();
                match &settings.auth {
                    AuthCredential::Password { password } => {
                        if form.password.value().is_empty() {
                            form.password.set_value(password.clone());
                        }
                    }
                    AuthCredential::PrivateKey { passphrase, .. } => {
                        if let Some(passphrase) = passphrase
                            && form.passphrase.value().is_empty()
                        {
                            form.passphrase.set_value(passphrase.clone());
                        }
                    }
                    AuthCredential::KeyboardInteractive => {}
                    AuthCredential::SshAgent { socket_path } => {
                        if let Some(socket_path) = socket_path
                            && form.agent_socket.value().is_empty()
                        {
                            form.agent_socket.set_value(socket_path.clone());
                        }
                    }
                }
            }
            Err(ProfileMutationError::CredentialRequired(AuthMethodKind::Password)) => {
                self.status_message =
                    Some("Your saved password wasn’t found. Enter it again.".into());
            }
            Err(ProfileMutationError::CredentialRequired(AuthMethodKind::PrivateKey)) => {
                self.status_message =
                    Some("Your saved key password wasn’t found. Enter it again.".into());
            }
            Err(error) => {
                warn!(?profile_id, %error, "could not load saved profile credential");
                self.status_message =
                    Some("Your saved sign-in details couldn’t be read. Enter them again.".into());
            }
        }
        cx.notify();
        true
    }

    /// Apply a profile from the Connect picker: prefill via `use_profile`,
    /// then ensure the popover is closed and the filter is cleared.
    pub(crate) fn select_connect_profile(&mut self, profile_id: ProfileId, cx: &mut Context<Self>) {
        self.use_profile(profile_id, cx);
        if let Some(form) = &mut self.connect_form_ui.form {
            form.profile_picker_open = false;
            form.ssh_config_picker_open = false;
            form.tailscale_picker_open = false;
            form.profile_picker_filter = InputState::new();
        }
        cx.notify();
    }

    /// Toggle the Tailscale device picker in Connect, loading nodes in the
    /// background on first open.
    pub(crate) fn toggle_connect_tailscale_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_load = {
            let Some(form) = &mut self.connect_form_ui.form else {
                return;
            };
            form.tailscale_picker_open = !form.tailscale_picker_open;
            if form.tailscale_picker_open {
                form.profile_picker_open = false;
                form.ssh_config_picker_open = false;
                form.profile_picker_filter = InputState::new();
                form.tailscale.selected_index = 0;
            }
            form.tailscale_picker_open && !form.tailscale.loaded && !form.tailscale.loading
        };
        if should_load {
            self.load_connect_tailscale_nodes(cx);
        }
        if self
            .connect_form_ui
            .form
            .as_ref()
            .is_some_and(|form| form.tailscale_picker_open)
        {
            // Trigger focus is deferred until the picker panel renders; focusing
            // before that leaves the handle unbound and swallows picker keys.
            let trigger_focus = self.connect_form_ui.tailscale_picker_trigger_focus.clone();
            window.defer(cx, move |window, cx| {
                window.focus(&trigger_focus, cx);
            });
        } else {
            self.focus_connect_field(window, cx);
        }
        cx.notify();
    }

    /// Shared background loader for Tailscale device pickers.
    pub(crate) fn spawn_load_tailscale_nodes(
        &mut self,
        cx: &mut Context<Self>,
        apply: impl FnOnce(
            &mut Self,
            Result<Vec<macsftp_core::TailscaleNode>, macsftp_core::TailscaleLoadError>,
            &mut Context<Self>,
        ) + 'static,
    ) {
        let load_task = cx
            .background_executor()
            .spawn(async move { macsftp_platform::load_tailscale_nodes() });
        cx.spawn(async move |workspace, cx| {
            let result = load_task.await;
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                apply(workspace, result, cx);
                cx.notify();
            }) {
                warn!(%error, "workspace closed before Tailscale status load completed");
            }
        })
        .detach();
        cx.notify();
    }

    /// Reload Tailscale devices for the Connect form picker in a background task.
    pub(crate) fn load_connect_tailscale_nodes(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.connect_form_ui.form else {
            return;
        };
        if form.tailscale.loading {
            return;
        }
        form.tailscale.loading = true;
        form.tailscale.error = None;
        // Process-wide so a reopened form never reuses an earlier form's value.
        static NEXT_TAILSCALE_LOAD_GENERATION: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let generation =
            NEXT_TAILSCALE_LOAD_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        form.tailscale.load_generation = generation;
        self.spawn_load_tailscale_nodes(cx, move |workspace, result, _cx| {
            workspace.apply_connect_tailscale_result(generation, result);
        });
    }

    pub(crate) fn apply_connect_tailscale_result(
        &mut self,
        generation: u64,
        result: Result<Vec<macsftp_core::TailscaleNode>, macsftp_core::TailscaleLoadError>,
    ) {
        // A load started by an earlier, since-closed form must not land here.
        if let Some(form) = &mut self.connect_form_ui.form
            && form.tailscale.load_generation == generation
        {
            form.tailscale.apply_load_result(result);
        }
    }

    /// Prefill Connect form endpoint fields from a selected Tailscale node.
    pub(crate) fn select_connect_tailscale_host(
        &mut self,
        address: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let node = self
            .connect_form_ui
            .form
            .as_ref()
            .and_then(|form| {
                form.tailscale
                    .entries
                    .iter()
                    .find(|node| node.address == address)
            })
            .cloned();
        let Some(node) = node else {
            return;
        };
        if let Some(form) = &mut self.connect_form_ui.form {
            let username = form.fields.username.value().to_string();
            form.detach_from_profile();
            form.route = ResolvedConnectionRoute::Direct;
            form.fields.prefill_endpoint(&node.address, 22, &username);
            form.error = None;
            form.tailscale_picker_open = false;
            form.profile_picker_open = false;
        }
        self.focus_connect_field(window, cx);
        self.show_status(
            format!("Prefilled from Tailscale node '{}'.", node.host_name).into(),
            cx,
        );
        cx.notify();
    }

    /// Toggle the `~/.ssh/config` host picker in Connect, loading entries in the
    /// background on first open.
    pub(crate) fn toggle_connect_ssh_config_picker(&mut self, cx: &mut Context<Self>) {
        let should_load = {
            let Some(form) = &mut self.connect_form_ui.form else {
                return;
            };
            form.ssh_config_picker_open = !form.ssh_config_picker_open;
            if form.ssh_config_picker_open {
                form.profile_picker_open = false;
                form.tailscale_picker_open = false;
                form.profile_picker_filter = InputState::new();
            }
            form.ssh_config_picker_open && !form.ssh_config.loaded && !form.ssh_config.loading
        };
        if should_load {
            self.load_connect_ssh_config(cx);
        }
        cx.notify();
    }

    /// Shared background loader for `~/.ssh/config` pickers (Connect & Settings).
    pub(crate) fn spawn_load_ssh_config(
        &mut self,
        cx: &mut Context<Self>,
        apply: impl FnOnce(
            &mut Self,
            Result<Vec<macsftp_core::SshConfigHostEntry>, macsftp_core::SshConfigLoadError>,
            &mut Context<Self>,
        ) + 'static,
    ) {
        let load_task = cx
            .background_executor()
            .spawn(async move { macsftp_platform::load_default_ssh_config() });
        cx.spawn(async move |workspace, cx| {
            let result = load_task.await;
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                apply(workspace, result, cx);
                cx.notify();
            }) {
                warn!(%error, "workspace closed before SSH config load completed");
            }
        })
        .detach();
        cx.notify();
    }

    /// Reload `~/.ssh/config` for the Connect form picker in a background task.
    pub(crate) fn load_connect_ssh_config(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.connect_form_ui.form else {
            return;
        };
        if form.ssh_config.loading {
            return;
        }
        form.ssh_config.loading = true;
        form.ssh_config.error = None;
        self.spawn_load_ssh_config(cx, |workspace, result, _cx| {
            let Some(form) = &mut workspace.connect_form_ui.form else {
                return;
            };
            form.ssh_config.loading = false;
            form.ssh_config.loaded = true;
            match result {
                Ok(entries) => {
                    form.ssh_config.entries = entries;
                    form.ssh_config.error = None;
                }
                Err(error) => {
                    form.ssh_config.entries.clear();
                    form.ssh_config.error = Some(error.to_string().into());
                }
            }
        });
    }

    /// Prefill Connect form fields from a selected `~/.ssh/config` host entry.
    pub(crate) fn select_connect_ssh_config_host(&mut self, alias: &str, cx: &mut Context<Self>) {
        let entry = self.connect_form_ui.form.as_ref().and_then(|form| {
            form.ssh_config
                .entries
                .iter()
                .find(|entry| entry.alias == alias)
                .cloned()
        });
        let Some(entry) = entry else {
            return;
        };
        if let Some(form) = &mut self.connect_form_ui.form {
            form.detach_from_profile();
            form.route = ResolvedConnectionRoute::Direct;
            form.fields.prefill_from_ssh_config(&entry);
            form.ssh_config_picker_open = false;
            form.profile_picker_open = false;
            form.error = None;
        }
        self.show_status(
            format!("Prefilled from SSH config '{}'.", entry.alias).into(),
            cx,
        );
    }

    /// Profiles visible in the Connect picker under the current filter.
    pub(crate) fn filtered_connect_profiles<'a>(
        &'a self,
        cx: &'a App,
    ) -> Vec<&'a ConnectionProfile> {
        let query = self
            .connect_form_ui
            .form
            .as_ref()
            .map(|form| form.profile_picker_filter.value().to_string())
            .unwrap_or_default();
        cx.resources()
            .profiles
            .profiles()
            .iter()
            .filter(|profile| profile_matches_filter(profile, &query))
            .collect()
    }

    /// Route keys typed while the connect form has focus to the
    /// focused field. Escape closes the profile picker first when open;
    /// otherwise it is left to the `CancelActiveModal` binding.
    pub(crate) fn handle_connect_form_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.connect_form_ui.form else {
            return;
        };
        let keystroke = &event.keystroke;

        if form.tailscale_picker_open {
            if keystroke.key == "escape" {
                form.tailscale_picker_open = false;
                self.focus_connect_field(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if keystroke.key == "enter" && !keystroke.modifiers.modified() {
                cx.stop_propagation();
                let rows_focused = self
                    .connect_form_ui
                    .tailscale_picker_rows_focus
                    .is_focused(window);
                if !rows_focused {
                    if form.tailscale.entries.is_empty() {
                        window.focus(&self.connect_form_ui.tailscale_picker_trigger_focus, cx);
                    } else {
                        window.focus(&self.connect_form_ui.tailscale_picker_rows_focus, cx);
                    }
                    cx.notify();
                    return;
                }
                let address = form
                    .tailscale
                    .entries
                    .get(form.tailscale.selected_index)
                    .map(|node| node.address.clone());
                if let Some(address) = address {
                    self.select_connect_tailscale_host(&address, window, cx);
                }
                return;
            }
            if keystroke.key == "space"
                && !keystroke.modifiers.modified()
                && self
                    .connect_form_ui
                    .tailscale_picker_trigger_focus
                    .is_focused(window)
            {
                cx.stop_propagation();
                if form.tailscale.entries.is_empty() {
                    window.focus(&self.connect_form_ui.tailscale_picker_trigger_focus, cx);
                } else {
                    window.focus(&self.connect_form_ui.tailscale_picker_rows_focus, cx);
                }
                cx.notify();
                return;
            }
            if keystroke.key == "up" || keystroke.key == "down" {
                let delta = if keystroke.key == "up" { -1 } else { 1 };
                self.move_tailscale_picker_selection(delta, window, cx);
                cx.stop_propagation();
                return;
            }
            if keystroke.key == "tab" {
                self.cycle_connect_focus(keystroke.modifiers.shift, window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            return;
        }

        if keystroke.key == "escape" {
            if form.profile_picker_open {
                form.close_profile_picker();
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            // When the picker is open, Enter selects the first filtered
            // profile (or no-ops if none) — never starts Connect.
            if form.profile_picker_open {
                let first_id = self
                    .filtered_connect_profiles(cx)
                    .first()
                    .map(|profile| profile.id);
                if let Some(profile_id) = first_id {
                    self.select_connect_profile(profile_id, cx);
                }
                return;
            }
            self.submit_connect_form(window, cx);
            return;
        }
        if keystroke.key == "tab" {
            self.cycle_connect_focus(keystroke.modifiers.shift, window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if form.profile_picker_open
            || !matches!(
                form.focused_field,
                ConnectField::Password | ConnectField::Passphrase
            )
        {
            return;
        }

        if keystroke.modifiers.platform && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let focused_field = form.focused_field;
                form.field_state_mut(focused_field).insert(&text);
                form.source_profile_id = None;
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        let focused_field = form.focused_field;
        let old_val = form.field_state_mut(focused_field).value().to_string();
        if form
            .field_state_mut(focused_field)
            .handle_keystroke(keystroke)
            == InputKeyResult::Handled
        {
            if form.field_state_mut(focused_field).value() != old_val {
                form.source_profile_id = None;
            }
            form.error = None;
            cx.stop_propagation();
            cx.notify();
        }
    }
}

impl Default for ConnectForm {
    fn default() -> Self {
        Self::empty()
    }
}
