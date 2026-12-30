use std::ops::{Deref, DerefMut};

use gpui_kit::base::input::InputEvent;
use gpui_kit::{App, Context, KeyDownEvent, SharedString, Window};
use macsftp_core::{
    AuthMethod, AuthMethodKind, ConnectionProfile, ConnectionRoute, ProfileId, RemotePath,
    is_bidi_or_control,
};
use macsftp_storage::{ProfileMutationError, ProfileSaveRequest};
use macsftp_ui::{InputKeyResult, InputState, PlainInput};
use tracing::warn;

use crate::resources::ActiveResources;
use crate::workspace::WorkspaceSurface;
use crate::workspace::connection_fields::{
    ConnectionFieldKind, ConnectionFields, step_field_focus,
};

/// Settings sidebar section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Editor,
    Profiles,
}

/// Focusable fields in the Settings → Profiles editor (Tab order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ProfileEditorField {
    Name,
    Host,
    Port,
    Username,
    Password,
    KeyPath,
    Passphrase,
    AgentSocket,
    DefaultRemotePath,
    ProxyCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileRouteKind {
    Direct,
    JumpHost,
    ProxyCommand,
}

impl ProfileEditorField {
    pub(crate) const fn as_connection_field(self) -> Option<ConnectionFieldKind> {
        match self {
            Self::Host => Some(ConnectionFieldKind::Host),
            Self::Port => Some(ConnectionFieldKind::Port),
            Self::Username => Some(ConnectionFieldKind::Username),
            Self::Password => Some(ConnectionFieldKind::Password),
            Self::KeyPath => Some(ConnectionFieldKind::KeyPath),
            Self::Passphrase => Some(ConnectionFieldKind::Passphrase),
            Self::AgentSocket => Some(ConnectionFieldKind::AgentSocket),
            Self::Name | Self::DefaultRemotePath | Self::ProxyCommand => None,
        }
    }

    pub(crate) fn placeholder(self) -> &'static str {
        match self.as_connection_field() {
            Some(kind) => kind.placeholder(),
            None => match self {
                Self::Name => "optional",
                Self::ProxyCommand => "ssh -W %h:%p bastion",
                Self::DefaultRemotePath => "/home/user",
                _ => "",
            },
        }
    }
}

/// Which passphrase state the profile editor is editing toward. Mirrors the
/// three states `AuthMethod::PrivateKey` can hold; replaces the old model
/// where typing a passphrase always remembered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassphrasePolicy {
    /// The key is not encrypted.
    NoPassphrase,
    /// The key needs a passphrase that is never persisted.
    AskEveryTime,
    /// The passphrase is remembered in the Keychain.
    Remember,
}

/// Editable profile draft shown in Settings → Profiles (right pane).
/// Secrets are never prefilled from Keychain; leave password blank on edit to keep.
pub(crate) struct ProfileEditorState {
    pub(crate) inputs: std::collections::HashMap<ProfileEditorField, PlainInput>,
    pub is_new: bool,
    pub profile_id: Option<ProfileId>,
    /// The saved profile this draft started from.
    saved: Option<ConnectionProfile>,
    pub name: InputState,
    pub fields: ConnectionFields,
    pub passphrase_policy: PassphrasePolicy,
    pub route_kind: ProfileRouteKind,
    pub jump_profile_id: Option<ProfileId>,
    pub proxy_command: InputState,
    pub default_remote_path: InputState,
    pub error: Option<SharedString>,
    pub secret_present_hint: bool,
    pub focused_field: ProfileEditorField,
}

impl Deref for ProfileEditorState {
    type Target = ConnectionFields;

    fn deref(&self) -> &Self::Target {
        &self.fields
    }
}

impl DerefMut for ProfileEditorState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.fields
    }
}

impl ProfileEditorState {
    pub fn blank() -> Self {
        Self {
            inputs: std::collections::HashMap::new(),
            is_new: true,
            profile_id: None,
            saved: None,
            name: InputState::new(),
            fields: ConnectionFields::empty(),
            passphrase_policy: PassphrasePolicy::Remember,
            route_kind: ProfileRouteKind::Direct,
            jump_profile_id: None,
            proxy_command: InputState::new(),
            default_remote_path: InputState::new(),
            error: None,
            secret_present_hint: false,
            focused_field: ProfileEditorField::Host,
        }
    }

    /// Prefill a new profile draft from a parsed `~/.ssh/config` host entry.
    pub fn from_ssh_config(entry: &macsftp_core::SshConfigHostEntry) -> Self {
        let mut editor = Self::blank();
        editor.name = InputState::with_value(entry.alias.clone());
        editor.fields.prefill_from_ssh_config(entry);
        editor.passphrase_policy = PassphrasePolicy::NoPassphrase;
        editor
    }

    /// Prefill non-secret fields. Password/passphrase stay empty (no Keychain prefill).
    pub fn from_profile(profile: &ConnectionProfile, secret_present: bool) -> Self {
        let mut editor = Self::blank();
        editor.is_new = false;
        editor.profile_id = Some(profile.id);
        editor.saved = Some(profile.clone());
        editor.name = InputState::with_value(profile.name.clone());
        editor.fields.prefill_from_profile(profile);
        editor.secret_present_hint = secret_present;
        if let Some(path) = &profile.default_remote_path {
            editor.default_remote_path = InputState::with_value(path.as_str().to_string());
        }
        if let AuthMethod::PrivateKey {
            has_passphrase,
            passphrase_ref,
            ..
        } = &profile.auth
        {
            editor.passphrase_policy = match (has_passphrase, passphrase_ref) {
                (_, Some(_)) => PassphrasePolicy::Remember,
                (true, None) => PassphrasePolicy::AskEveryTime,
                (false, None) => PassphrasePolicy::NoPassphrase,
            };
        }
        match &profile.route {
            ConnectionRoute::Direct => {}
            ConnectionRoute::JumpHost { profile_id } => {
                editor.route_kind = ProfileRouteKind::JumpHost;
                editor.jump_profile_id = Some(*profile_id);
            }
            ConnectionRoute::ProxyCommand { command } => {
                editor.route_kind = ProfileRouteKind::ProxyCommand;
                editor.proxy_command = InputState::with_value(command.clone());
            }
        }
        editor
    }

    fn has_unsaved_edits(&self) -> bool {
        let original = match &self.saved {
            Some(profile) => Self::from_profile(profile, self.secret_present_hint),
            None => Self::blank(),
        };
        let text = |editor: &Self| {
            [
                &editor.name,
                &editor.fields.host,
                &editor.fields.port,
                &editor.fields.username,
                &editor.fields.key_path,
                &editor.fields.agent_socket,
                &editor.proxy_command,
                &editor.default_remote_path,
            ]
            .map(|input| input.value().to_string())
        };
        !self.password.value().is_empty()
            || !self.passphrase.value().is_empty()
            || self.auth_method != original.auth_method
            || self.passphrase_policy != original.passphrase_policy
            || self.route_kind != original.route_kind
            || self.jump_profile_id != original.jump_profile_id
            || text(self) != text(&original)
    }

    pub(crate) fn field_order(&self) -> &'static [ProfileEditorField] {
        match (self.auth_method, self.route_kind) {
            (AuthMethodKind::Password, ProfileRouteKind::ProxyCommand) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::Password,
                ProfileEditorField::ProxyCommand,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::Password, _) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::Password,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::PrivateKey, ProfileRouteKind::ProxyCommand) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::KeyPath,
                ProfileEditorField::Passphrase,
                ProfileEditorField::ProxyCommand,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::PrivateKey, _) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::KeyPath,
                ProfileEditorField::Passphrase,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::KeyboardInteractive, ProfileRouteKind::ProxyCommand) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::ProxyCommand,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::KeyboardInteractive, _) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::SshAgent, ProfileRouteKind::ProxyCommand) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::AgentSocket,
                ProfileEditorField::ProxyCommand,
                ProfileEditorField::DefaultRemotePath,
            ],
            (AuthMethodKind::SshAgent, _) => &[
                ProfileEditorField::Name,
                ProfileEditorField::Host,
                ProfileEditorField::Port,
                ProfileEditorField::Username,
                ProfileEditorField::AgentSocket,
                ProfileEditorField::DefaultRemotePath,
            ],
        }
    }

    pub(crate) fn field_state_mut(&mut self, field: ProfileEditorField) -> &mut InputState {
        match field.as_connection_field() {
            Some(kind) => self.fields.field_state_mut(kind),
            None => match field {
                ProfileEditorField::Name => &mut self.name,
                ProfileEditorField::DefaultRemotePath => &mut self.default_remote_path,
                ProfileEditorField::ProxyCommand => &mut self.proxy_command,
                _ => unreachable!("non-connection field handled above"),
            },
        }
    }

    pub(crate) fn set_auth_method(&mut self, method: AuthMethodKind) {
        self.auth_method = method;
        if !self.field_order().contains(&self.focused_field) {
            self.focused_field = match method {
                AuthMethodKind::Password => ProfileEditorField::Password,
                AuthMethodKind::PrivateKey => ProfileEditorField::KeyPath,
                AuthMethodKind::KeyboardInteractive | AuthMethodKind::SshAgent => {
                    ProfileEditorField::Username
                }
            };
        }
    }

    /// Switch the passphrase state this editor will save. The typed value is
    /// kept as-is so switching back to Remember restores what was entered.
    pub(crate) fn set_passphrase_policy(&mut self, policy: PassphrasePolicy) {
        self.passphrase_policy = policy;
    }

    pub(crate) fn set_route_kind(&mut self, route_kind: ProfileRouteKind) {
        self.route_kind = route_kind;
        if !self.field_order().contains(&self.focused_field) {
            self.focused_field = ProfileEditorField::Host;
        }
    }

    pub(crate) fn set_jump_profile(&mut self, profile_id: ProfileId) {
        self.jump_profile_id = Some(profile_id);
    }

    fn cycle_focus(&mut self, backwards: bool) {
        self.focused_field = step_field_focus(self.field_order(), self.focused_field, backwards);
    }
}

/// Case-insensitive match on profile name, host, or username.
/// Empty / whitespace-only query matches every profile.
fn unique_imported_profile_name(
    base: &str,
    existing_names_lower: &mut std::collections::HashSet<String>,
) -> String {
    let trimmed = base.trim();
    let base_name = if trimmed.is_empty() {
        "SSH Host"
    } else {
        trimmed
    };
    if existing_names_lower.insert(base_name.to_lowercase()) {
        return base_name.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base_name} ({suffix})");
        if existing_names_lower.insert(candidate.to_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

pub(crate) fn profile_matches_filter(profile: &ConnectionProfile, query: &str) -> bool {
    if query.trim().is_empty() {
        return true;
    }
    let q = query.to_lowercase();
    profile.name.to_lowercase().contains(&q)
        || profile.host.to_lowercase().contains(&q)
        || profile.username.to_lowercase().contains(&q)
}

type TailnetHostsLoader =
    fn() -> Result<macsftp_core::TailnetHosts, macsftp_core::TailscaleLoadError>;

#[cfg(test)]
thread_local! {
    static TAILNET_HOSTS_LOADER: std::cell::Cell<Option<TailnetHostsLoader>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_tailnet_hosts_loader(loader: Option<TailnetHostsLoader>) {
    TAILNET_HOSTS_LOADER.with(|cell| cell.set(loader));
}

/// Tests never consult the developer's own tailnet.
#[cfg(test)]
fn tailnet_hosts_loader() -> TailnetHostsLoader {
    TAILNET_HOSTS_LOADER
        .with(|loader| loader.get())
        .unwrap_or(|| Err(macsftp_core::TailscaleLoadError::NotInstalled))
}

#[cfg(not(test))]
fn tailnet_hosts_loader() -> TailnetHostsLoader {
    macsftp_platform::load_tailnet_hosts
}

/// One-line label for the settings profile list.
pub(crate) fn profile_list_label(
    profile: &ConnectionProfile,
    tailnet: Option<&macsftp_core::TailnetHosts>,
) -> String {
    format!(
        "{} · {}@{}:{} · {} · {}",
        profile.name,
        profile.username,
        profile.host,
        profile.port,
        macsftp_core::connection_route_label(&profile.route),
        macsftp_core::host_transport_label(&profile.host, tailnet)
    )
}

fn profile_secret_present(profile_id: ProfileId, cx: &App) -> bool {
    match cx.resources().profiles.has_saved_secret(profile_id) {
        Ok(present) => present,
        Err(error) => {
            warn!(?profile_id, %error, "could not inspect saved profile credential");
            false
        }
    }
}

impl crate::workspace::Workspace {
    pub(crate) fn prepare_profile_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.surface != WorkspaceSurface::Settings
            || self.settings.section != SettingsSection::Profiles
        {
            return;
        }
        let Some(editor) = self.settings.profile_editor.as_mut() else {
            return;
        };
        let fresh = editor.inputs.is_empty();
        for field in editor.field_order().to_vec() {
            if matches!(
                field,
                ProfileEditorField::Password | ProfileEditorField::Passphrase
            ) {
                continue;
            }
            let value = editor.field_state_mut(field).value().to_string();
            let input = editor.inputs.entry(field).or_insert_with(|| {
                PlainInput::new(
                    &value,
                    field.placeholder(),
                    window,
                    cx,
                    move |workspace, input, event, window, cx| {
                        let Some(editor) = workspace.settings.profile_editor.as_mut() else {
                            return;
                        };
                        if editor
                            .inputs
                            .get(&field)
                            .is_none_or(|binding| binding.state() != input)
                        {
                            return;
                        }
                        match event {
                            InputEvent::Change => {
                                editor
                                    .field_state_mut(field)
                                    .set_value(input.read(cx).value().to_string());
                                editor.error = None;
                                editor.focused_field = field;
                            }
                            InputEvent::PressEnter {
                                secondary: false,
                                shift: false,
                            } => workspace.save_profile_editor(cx),
                            InputEvent::Focus
                                if editor
                                    .inputs
                                    .get(&field)
                                    .is_some_and(|binding| binding.is_focused(window, cx)) =>
                            {
                                editor.focused_field = field;
                                workspace.settings.profile_filter_focused = false;
                            }
                            _ => {}
                        }
                        cx.notify();
                    },
                )
            });
            input.sync(&value, window, cx);
        }
        if !self.settings.profile_filter_focused
            && (fresh || self.modal_focus.is_focused(window))
            && let Some(input) = editor.inputs.get(&editor.focused_field)
        {
            input.focus(window, cx);
        }
    }

    pub(crate) fn cycle_profile_focus(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.settings.profile_editor.as_mut() else {
            return;
        };
        if let Some((&field, _)) = editor
            .inputs
            .iter()
            .find(|(_, input)| input.is_focused(window, cx))
        {
            editor.focused_field = field;
        }
        editor.cycle_focus(backwards);
        self.focus_profile_field(window, cx);
        cx.notify();
    }

    pub(crate) fn focus_profile_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.settings.profile_editor.as_ref() else {
            return;
        };
        if let Some(input) = editor.inputs.get(&editor.focused_field) {
            input.focus(window, cx);
        } else {
            window.focus(&self.modal_focus, cx);
        }
    }

    /// Refresh tailnet membership in the background so profile labels
    /// reflect the devices actually on the local tailnet.
    pub(crate) fn refresh_tailnet_hosts(&mut self, cx: &mut Context<Self>) {
        if self.settings.tailnet.loading {
            return;
        }
        self.settings.tailnet.loading = true;
        let loader = tailnet_hosts_loader();
        let load_task = cx.background_executor().spawn(async move { loader() });
        cx.spawn(async move |workspace, cx| {
            let result = load_task.await;
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                workspace.settings.tailnet.loading = false;
                match result {
                    Ok(hosts) => workspace.settings.tailnet.hosts = Some(hosts),
                    // Which hosts belong to the tailnet does not change when
                    // Tailscale is briefly unreachable or turned off.
                    Err(error) => {
                        tracing::debug!(?error, "tailnet membership unavailable for labels");
                    }
                }
                cx.notify();
            }) {
                warn!(%error, "workspace closed before tailnet membership load completed");
            }
        })
        .detach();
    }

    pub(crate) fn set_settings_section(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        self.settings.section = section;
        if section == SettingsSection::Profiles {
            self.refresh_tailnet_hosts(cx);
            self.settings.servers_detail_open = false;
            let profiles = cx.resources().profiles.profiles();
            if self
                .settings
                .selected_profile_id
                .is_none_or(|id| profiles.iter().all(|p| p.id != id))
            {
                self.settings.selected_profile_id = profiles.first().map(|p| p.id);
            }
            if let Some(id) = self.settings.selected_profile_id {
                let secret_present = cx
                    .resources()
                    .profiles
                    .find_profile(id)
                    .map(|profile| profile_secret_present(profile.id, cx))
                    .unwrap_or(false);
                if let Some(profile) = cx.resources().profiles.find_profile(id).cloned() {
                    self.settings.profile_editor =
                        Some(ProfileEditorState::from_profile(&profile, secret_present));
                }
            } else if self
                .settings
                .profile_editor
                .as_ref()
                .is_none_or(|e| !e.is_new)
            {
                self.settings.profile_editor = None;
            }
        }
        cx.notify();
    }

    /// Reopen the current draft when it edits `profile_id` (`None` for a new
    /// server) and holds unsaved edits. Going back to the compact list hides
    /// the draft without discarding it.
    fn resume_profile_draft(
        &mut self,
        profile_id: Option<ProfileId>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editor) = self.settings.profile_editor.as_mut() else {
            return false;
        };
        if editor.profile_id != profile_id || !editor.has_unsaved_edits() {
            return false;
        }
        // Rebuilding the inputs moves focus into the editor on the next render.
        editor.inputs.clear();
        cx.notify();
        true
    }

    pub(crate) fn select_profile_in_settings(&mut self, id: ProfileId, cx: &mut Context<Self>) {
        self.settings.profile_filter_focused = false;
        self.settings.ssh_config_import_open = false;
        self.settings.servers_detail_open = true;
        if !self.resume_profile_draft(Some(id), cx) {
            self.load_profile_editor(id, cx);
        }
    }

    pub(crate) fn start_new_profile(&mut self, cx: &mut Context<Self>) {
        self.settings.profile_filter_focused = false;
        self.settings.ssh_config_import_open = false;
        self.settings.servers_detail_open = true;
        if self.resume_profile_draft(None, cx) {
            return;
        }
        self.settings.selected_profile_id = None;
        self.settings.profile_editor = Some(ProfileEditorState::blank());
        self.settings.editor_scroll = gpui_kit::ScrollHandle::new();
        cx.notify();
    }

    pub(crate) fn close_servers_detail(&mut self, cx: &mut Context<Self>) {
        self.settings.servers_detail_open = false;
        self.settings.ssh_config_import_open = false;
        cx.notify();
    }

    pub(crate) fn load_profile_editor(&mut self, id: ProfileId, cx: &mut Context<Self>) {
        let Some(profile) = cx.resources().profiles.find_profile(id).cloned() else {
            return;
        };
        let secret_present = profile_secret_present(profile.id, cx);
        self.settings.profile_filter_focused = false;
        self.settings.ssh_config_import_open = false;
        self.settings.servers_detail_open = true;
        self.settings.selected_profile_id = Some(id);
        self.settings.profile_editor =
            Some(ProfileEditorState::from_profile(&profile, secret_present));
        self.settings.editor_scroll = gpui_kit::ScrollHandle::new();
        cx.notify();
    }

    pub(crate) fn open_ssh_config_import(&mut self, cx: &mut Context<Self>) {
        self.settings.profile_filter_focused = false;
        self.settings.profile_editor = None;
        self.settings.servers_detail_open = true;
        self.settings.ssh_config_import_open = true;
        self.settings.ssh_config_import_error = None;
        if !self.settings.ssh_config.loaded && !self.settings.ssh_config.loading {
            self.load_settings_ssh_config(cx);
        }
        cx.notify();
    }

    pub(crate) fn close_ssh_config_import(&mut self, cx: &mut Context<Self>) {
        self.settings.ssh_config_import_open = false;
        self.settings.ssh_config_import_error = None;
        self.settings.servers_detail_open = false;
        cx.notify();
    }

    pub(crate) fn load_settings_ssh_config(&mut self, cx: &mut Context<Self>) {
        if self.settings.ssh_config.loading {
            return;
        }
        self.settings.ssh_config.loading = true;
        self.settings.ssh_config.error = None;
        self.settings.ssh_config_import_error = None;
        self.spawn_load_ssh_config(cx, |workspace, result, _cx| {
            workspace.settings.ssh_config.loading = false;
            workspace.settings.ssh_config.loaded = true;
            match result {
                Ok(entries) => {
                    workspace.settings.ssh_config_selected_aliases =
                        entries.iter().map(|entry| entry.alias.clone()).collect();
                    workspace.settings.ssh_config.entries = entries;
                    workspace.settings.ssh_config.error = None;
                }
                Err(error) => {
                    workspace.settings.ssh_config.entries.clear();
                    workspace.settings.ssh_config_selected_aliases.clear();
                    workspace.settings.ssh_config.error = Some(error.to_string().into());
                }
            }
        });
    }

    pub(crate) fn toggle_ssh_config_import_alias(&mut self, alias: &str, cx: &mut Context<Self>) {
        if !self.settings.ssh_config_selected_aliases.remove(alias) {
            self.settings
                .ssh_config_selected_aliases
                .insert(alias.to_string());
        }
        cx.notify();
    }

    pub(crate) fn import_ssh_config_entry_into_editor(
        &mut self,
        alias: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .settings
            .ssh_config
            .entries
            .iter()
            .find(|entry| entry.alias == alias)
            .cloned()
        else {
            return;
        };
        self.settings.ssh_config_import_open = false;
        self.settings.ssh_config_import_error = None;
        self.settings.selected_profile_id = None;
        let mut existing_names: std::collections::HashSet<String> = cx
            .resources()
            .profiles
            .profiles()
            .iter()
            .map(|profile| profile.name.to_lowercase())
            .collect();
        let mut editor = ProfileEditorState::from_ssh_config(&entry);
        editor.name = InputState::with_value(unique_imported_profile_name(
            &entry.alias,
            &mut existing_names,
        ));
        self.settings.profile_editor = Some(editor);
        self.settings.editor_scroll = gpui_kit::ScrollHandle::new();
        cx.notify();
    }

    pub(crate) fn import_selected_ssh_config_hosts(&mut self, cx: &mut Context<Self>) {
        self.settings.ssh_config_import_error = None;
        let selected_entries: Vec<macsftp_core::SshConfigHostEntry> = self
            .settings
            .ssh_config
            .entries
            .iter()
            .filter(|entry| {
                self.settings
                    .ssh_config_selected_aliases
                    .contains(&entry.alias)
            })
            .cloned()
            .collect();
        if selected_entries.is_empty() {
            return;
        }

        let fallback_user = std::env::var("USER")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        let mut existing_names: std::collections::HashSet<String> = cx
            .resources()
            .profiles
            .profiles()
            .iter()
            .map(|profile| profile.name.to_lowercase())
            .collect();

        let mut imported_count = 0usize;
        let mut skipped_no_user = 0usize;
        let mut save_error: Option<String> = None;
        let mut last_imported_id = None;

        for entry in selected_entries {
            let Some(username) = entry
                .username
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| fallback_user.clone())
            else {
                skipped_no_user += 1;
                continue;
            };
            let profile_id = match cx.resources().profiles.next_profile_id() {
                Ok(id) => id,
                Err(error) => {
                    warn!(%error, "failed to allocate profile id during SSH config import");
                    save_error = Some(format!("Could not allocate a connection ID: {error}"));
                    break;
                }
            };
            let name = unique_imported_profile_name(&entry.alias, &mut existing_names);
            let auth = match entry.to_auth_method() {
                AuthMethod::PrivateKey { key_path, .. } => {
                    macsftp_storage::ProfileAuthUpdate::PrivateKey {
                        key_path,
                        passphrase: macsftp_storage::PrivateKeyPassphraseUpdate::NoPassphrase,
                    }
                }
                AuthMethod::SshAgent { socket_path } => {
                    macsftp_storage::ProfileAuthUpdate::SshAgent { socket_path }
                }
                AuthMethod::Password { .. } | AuthMethod::KeyboardInteractive => continue,
            };
            let request = ProfileSaveRequest {
                profile_id,
                name,
                host: entry.host_name,
                port: entry.port,
                username,
                auth,
                route: ConnectionRoute::Direct,
                default_remote_path: None,
            };
            match cx.resources_mut().profiles.save_request(request) {
                Ok(outcome) => {
                    imported_count += 1;
                    last_imported_id = Some(outcome.profile.id);
                }
                Err(error) => {
                    warn!(%error, "failed to import SSH config host entry");
                    save_error = Some(format!("Could not save '{}' ({error}).", entry.alias));
                    break;
                }
            }
        }

        if let Some(error) = save_error {
            self.settings.ssh_config_import_error = Some(error.into());
            cx.notify();
            return;
        }

        self.settings.ssh_config_import_open = false;
        if let Some(id) = last_imported_id {
            self.load_profile_editor(id, cx);
        }
        let message = match (imported_count, skipped_no_user) {
            (0, 0) => "No connections were imported.".to_string(),
            (0, skipped) => {
                format!("Skipped {skipped} SSH config host(s) missing a username.")
            }
            (count, 0) => format!("Imported {count} server(s) from ~/.ssh/config."),
            (count, skipped) => format!(
                "Imported {count} server(s) from ~/.ssh/config ({skipped} skipped without username)."
            ),
        };
        self.show_status(message.into(), cx);
    }

    /// Allocate a fresh stable profile id from the persisted high-water mark.
    pub(crate) fn next_profile_id(&mut self, cx: &App) -> Option<ProfileId> {
        match cx.resources().profiles.next_profile_id() {
            Ok(profile_id) => Some(profile_id),
            Err(error) => {
                self.status_message = Some(format!("A server couldn’t be created: {error}").into());
                None
            }
        }
    }

    /// Validate the profile editor and submit one storage transaction. An
    /// empty password on edit asks storage to keep the existing credential.
    pub(crate) fn save_profile_editor(&mut self, cx: &mut Context<Self>) {
        let validation = {
            let Some(editor) = self.settings.profile_editor.as_ref() else {
                return;
            };
            let endpoint = match editor.fields.validate_endpoint() {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error = Some(error);
                    }
                    cx.notify();
                    return;
                }
            };
            let entered_name = editor.name.value().trim().to_string();
            if entered_name.chars().any(is_bidi_or_control) {
                if let Some(editor) = self.settings.profile_editor.as_mut() {
                    editor.error = Some("Server name contains invalid characters.".into());
                }
                cx.notify();
                return;
            }
            let default_remote_path_text = editor.default_remote_path.value().trim().to_string();
            if default_remote_path_text.chars().any(is_bidi_or_control) {
                if let Some(editor) = self.settings.profile_editor.as_mut() {
                    editor.error = Some("Initial folder path contains invalid characters.".into());
                }
                cx.notify();
                return;
            }
            let auth = match editor.fields.build_profile_auth(editor.passphrase_policy) {
                Ok(auth) => auth,
                Err(error) => {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error = Some(error);
                    }
                    cx.notify();
                    return;
                }
            };
            (
                endpoint,
                editor.is_new,
                editor.profile_id,
                entered_name,
                default_remote_path_text,
                auth,
                editor.route_kind,
                editor.jump_profile_id,
                editor.proxy_command.value().trim().to_string(),
            )
        };
        let (
            endpoint,
            is_new,
            editor_profile_id,
            entered_name,
            default_remote_path_text,
            auth,
            route_kind,
            jump_profile_id,
            proxy_command,
        ) = validation;
        let host = endpoint.host;
        let port = endpoint.port;
        let username = endpoint.username;

        let profile_id = match (is_new, editor_profile_id) {
            (false, Some(id)) if cx.resources().profiles.find_profile(id).is_some() => id,
            _ => {
                let Some(profile_id) = self.next_profile_id(cx) else {
                    cx.notify();
                    return;
                };
                profile_id
            }
        };

        let name = if entered_name.is_empty() {
            format!("{username}@{host}")
        } else {
            entered_name
        };

        let default_remote_path = (!default_remote_path_text.is_empty())
            .then(|| RemotePath::new(default_remote_path_text));

        let route = match route_kind {
            ProfileRouteKind::Direct => ConnectionRoute::Direct,
            ProfileRouteKind::JumpHost => {
                let Some(jump_profile_id) = jump_profile_id else {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error = Some("Select a server for the intermediate server.".into());
                    }
                    cx.notify();
                    return;
                };
                if jump_profile_id == profile_id {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error =
                            Some("A server can’t use itself as an intermediate server.".into());
                    }
                    cx.notify();
                    return;
                }
                if let Some(jump) = cx.resources().profiles.find_profile(jump_profile_id)
                    && !matches!(jump.route, ConnectionRoute::Direct)
                {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error =
                            Some("Intermediate server must use a direct connection.".into());
                    }
                    cx.notify();
                    return;
                }
                ConnectionRoute::JumpHost {
                    profile_id: jump_profile_id,
                }
            }
            ProfileRouteKind::ProxyCommand => {
                if proxy_command.trim().is_empty() {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error = Some("Enter a connection command.".into());
                    }
                    cx.notify();
                    return;
                }
                if proxy_command.contains('\0') || proxy_command.chars().any(is_bidi_or_control) {
                    if let Some(editor) = self.settings.profile_editor.as_mut() {
                        editor.error =
                            Some("Connection command contains invalid characters.".into());
                    }
                    cx.notify();
                    return;
                }
                ConnectionRoute::ProxyCommand {
                    command: proxy_command,
                }
            }
        };

        let request = ProfileSaveRequest {
            profile_id,
            name: name.clone(),
            host,
            port,
            username,
            auth,
            route,
            default_remote_path,
        };
        match cx.resources_mut().profiles.save_request(request) {
            Ok(outcome) => {
                for error in outcome.cleanup_warnings {
                    warn!(
                        ?profile_id,
                        %error,
                        "could not remove obsolete Keychain secret after profile update"
                    );
                }
                let secret_present = profile_secret_present(outcome.profile.id, cx);
                self.settings.selected_profile_id = Some(outcome.profile.id);
                self.settings.profile_editor = Some(ProfileEditorState::from_profile(
                    &outcome.profile,
                    secret_present,
                ));
                self.show_status(format!("Connection saved: '{}'.", name).into(), cx);
            }
            Err(error) => {
                let message = match error {
                    ProfileMutationError::CredentialRequired(AuthMethodKind::Password) => {
                        "Enter a password.".to_string()
                    }
                    other => format!("The connection couldn’t be saved: {other}"),
                };
                if let Some(editor) = self.settings.profile_editor.as_mut() {
                    editor.error = Some(message.clone().into());
                }
                self.show_status(message.into(), cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn filtered_profiles<'a>(
        &self,
        profiles: &'a [ConnectionProfile],
    ) -> Vec<&'a ConnectionProfile> {
        profiles
            .iter()
            .filter(|profile| profile_matches_filter(profile, self.settings.profile_filter.value()))
            .collect()
    }

    /// Remove a saved profile and its credentials, then decouple non-secret
    /// references held by recents and live tabs.
    pub(crate) fn delete_profile(&mut self, profile_id: ProfileId, cx: &mut Context<Self>) {
        match cx
            .resources_mut()
            .profiles
            .delete_profile_and_credentials(profile_id)
        {
            Ok(outcome) => {
                for error in outcome.cleanup_warnings {
                    warn!(
                        ?profile_id,
                        %error,
                        "could not remove Keychain secret for deleted profile"
                    );
                }
                if outcome.deleted {
                    if let Err(error) = cx.resources_mut().recents.forget_profile(profile_id.0) {
                        warn!(
                            ?profile_id,
                            %error,
                            "could not decouple recents from deleted profile"
                        );
                    }
                    for tab in self.state.all_tabs_mut() {
                        if let Some(remote) = tab.remote_mut() {
                            if remote.profile_id == Some(profile_id) {
                                remote.profile_id = None;
                            }
                            if let Some(target) = remote.restored_target.as_mut()
                                && target.profile_id == Some(profile_id)
                            {
                                target.profile_id = None;
                            }
                        }
                    }
                    self.show_status("Server deleted.".into(), cx);
                }
            }
            Err(error) => {
                self.status_message =
                    Some(format!("The server couldn’t be deleted: {error}").into());
            }
        }
        cx.notify();
    }

    /// Focus the Profiles list filter field (click or explicit focus).
    pub(crate) fn focus_profile_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.profile_filter_focused = true;
        self.focus_text_input(super::TextInputTarget::ProfileFilter, window, cx);
        cx.notify();
    }

    /// Arm the profile-delete confirmation modal. Does not remove anything yet.
    pub(crate) fn request_delete_profile(
        &mut self,
        id: ProfileId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.profile_delete_confirm = Some(id);
        window.focus(&self.modal_focus, cx);
        cx.notify();
    }

    /// User confirmed: delete the profile (store + Keychain) and refresh settings selection.
    pub(crate) fn confirm_delete_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.settings.profile_delete_confirm.take() else {
            return;
        };
        self.delete_profile(id, cx);
        if self.settings.selected_profile_id == Some(id) {
            self.settings.selected_profile_id = None;
            self.settings.profile_editor = None;
            // Reselect the first remaining profile when Profiles is the active section.
            if self.settings.section == SettingsSection::Profiles {
                self.set_settings_section(SettingsSection::Profiles, cx);
            }
        }
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    /// Dismiss the profile-delete confirmation without deleting.
    pub(crate) fn cancel_delete_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.profile_delete_confirm = None;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    /// Leave Settings: discard unsaved editor drafts (including New Profile)
    /// and return to the Files surface.
    pub(crate) fn leave_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.profile_editor = None;
        self.settings.selected_profile_id = None;
        self.settings.profile_filter = InputState::new();
        self.settings.profile_filter_focused = false;
        self.settings.bandwidth_inputs_synced = false;
        self.settings.exclude_pattern_input = InputState::new();
        self.settings.profile_delete_confirm = None;
        self.settings.section = SettingsSection::General;
        self.surface = WorkspaceSurface::Files;
        self.restore_focus_after_modal(window, cx);
        cx.notify();
    }

    pub(crate) fn handle_profile_editor_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.profile_filter_focused {
            return;
        }
        let Some(editor) = self.settings.profile_editor.as_mut() else {
            return;
        };
        let keystroke = &event.keystroke;

        if keystroke.key == "enter" && !keystroke.modifiers.modified() {
            cx.stop_propagation();
            self.save_profile_editor(cx);
            return;
        }
        if keystroke.key == "tab" {
            self.cycle_profile_focus(keystroke.modifiers.shift, window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if !matches!(
            editor.focused_field,
            ProfileEditorField::Password | ProfileEditorField::Passphrase
        ) {
            return;
        }
        if keystroke.modifiers.platform && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let focused_field = editor.focused_field;
                editor.field_state_mut(focused_field).insert(&text);
                editor.error = None;
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        let focused_field = editor.focused_field;
        if editor
            .field_state_mut(focused_field)
            .handle_keystroke(keystroke)
            == InputKeyResult::Handled
        {
            editor.error = None;
            cx.stop_propagation();
            cx.notify();
        }
    }
}
