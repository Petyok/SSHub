use super::*;

impl App {
    pub fn enter_host_form(
        &mut self,
        existing: Option<&ManagedHost>,
        metadata_only: bool,
    ) -> Result<()> {
        self.host_notice = None;
        self.load_groups()?;
        if self.identities.is_empty() {
            self.identities = self.store.list_identities()?;
        }

        // NOTE: no identity prefill here on purpose. New hosts start on the
        // "(inherit from group)" picker row and edits keep unset as inherit;
        // group defaults resolve dynamically at connect time.

        let form = if let Some(managed) = existing {
            // Multi-select: pre-check every non-reserved group the host belongs
            // to (Favorites is excluded — it's toggled via `f`).
            let group_ids: std::collections::BTreeSet<i64> = managed
                .groups
                .iter()
                .filter(|g| !g.reserved)
                .map(|g| g.id)
                .collect();
            // Highlight the host's primary group's row in the dropdown.
            let group_index = managed
                .group_id
                .and_then(|gid| self.groups.iter().position(|g| g.id == gid))
                .unwrap_or(0);
            // Row 0 of the identity picker is "(inherit from group)"; rows
            // 1..=len are the identities. Unset (or dangling) inherits.
            let identity_index = managed
                .identity_id
                .and_then(|iid| self.identities.iter().position(|i| i.id == iid))
                .map(|p| p + 1)
                .unwrap_or(0);

            let start_field = if metadata_only {
                HostFormField::Label
            } else {
                HostFormField::Address
            };
            let start_cursor = if metadata_only {
                text_input::char_len(managed.label.as_deref().unwrap_or(""))
            } else {
                text_input::char_len(&managed.address)
            };

            let (stored_password, secret_readable) =
                self.stored_secret_checked(&crate::credentials::host_key(managed.id));
            if !secret_readable {
                self.host_notice = Some(
                    "Could not read the stored password from your credential store —                      the field is blank, and nothing is changed unless you type one"
                        .into(),
                );
            }

            HostFormEdit {
                id: Some(managed.id),
                address: managed.address.clone(),
                username: managed
                    .username
                    .clone()
                    .or_else(|| managed.identity.as_ref().and_then(|i| i.username.clone()))
                    .unwrap_or_default(),
                label: managed.label.clone().unwrap_or_default(),
                name: managed.name.clone(),
                port: managed.port.map(|p| p.to_string()).unwrap_or_default(),
                group_index,
                group_ids,
                identity_index,
                tags: managed.tags.join(", "),
                proxy_jump: managed.proxy_jump.clone().unwrap_or_default(),
                forward_agent: managed.forward_agent,
                remote_command: managed.remote_command.clone().unwrap_or_default(),
                transport: managed.transport,
                session_logging: managed.session_logging,
                ping: managed.ping,
                os_icon_index: os_icon_index_from_option(&managed.os_icon),
                password: stored_password.clone(),
                password_original: stored_password,
                has_password: managed.has_password,
                secret_lookup: managed.secret_lookup.clone().unwrap_or_default(),
                password_revealed: false,
                field: start_field,
                cursor: start_cursor,
                metadata_only,
                editing: true,
                edit_snapshot: String::new(),
                dirty: false,
            }
        } else {
            // Prefill the group from the navigator selection (Favorites never
            // pre-checks anything). Identity starts on the "(inherit from
            // group)" row: group defaults resolve dynamically at connect
            // time, so pinning today's default would only freeze the host.
            let selected_group_id = self
                .selected_host_group_id()
                .filter(|gid| self.groups.iter().any(|g| g.id == *gid));
            let group_ids: std::collections::BTreeSet<i64> =
                selected_group_id.into_iter().collect();
            let group_index = selected_group_id
                .and_then(|gid| self.groups.iter().position(|g| g.id == gid))
                .unwrap_or(0);
            let identity_index = 0;

            HostFormEdit {
                id: None,
                address: String::new(),
                username: String::new(),
                label: String::new(),
                name: String::new(),
                port: String::new(),
                group_index,
                group_ids,
                identity_index,
                tags: String::new(),
                proxy_jump: String::new(),
                forward_agent: None,
                remote_command: String::new(),
                transport: None,
                session_logging: crate::session_log::SessionLoggingOverride::Inherit,
                ping: crate::session_log::SessionLoggingOverride::Inherit,
                os_icon_index: 0,
                password: String::new(),
                password_original: String::new(),
                has_password: false,
                secret_lookup: String::new(),
                password_revealed: false,
                field: HostFormField::Address,
                cursor: 0,
                metadata_only: false,
                editing: true,
                edit_snapshot: String::new(),
                dirty: false,
            }
        };

        self.host_form = Some(form);
        self.hop_editor = hop_editor::HopEditor::default();
        self.mode = AppMode::HostForm;
        Ok(())
    }

    pub(crate) fn cancel_host_form(&mut self) -> Result<()> {
        if self.host_form.as_ref().is_some_and(|f| f.dirty) {
            self.mode = AppMode::ConfirmDiscard;
        } else {
            self.discard_host_form()?;
        }
        Ok(())
    }

    pub(crate) fn discard_host_form(&mut self) -> Result<()> {
        // The loop hint belongs to the form it opened with; leaving it behind
        // would sit on the footer rule of the map.
        if self
            .host_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("jump loop"))
        {
            self.host_notice = None;
        }
        self.host_form = None;
        self.mode = AppMode::Normal;
        Ok(())
    }

    pub(crate) fn save_host_form(&mut self) -> Result<()> {
        let Some(form) = self.host_form.take() else {
            self.mode = AppMode::Normal;
            return Ok(());
        };

        // Multi-select groups: the authoritative set is `form.group_ids`,
        // ordered here by the group list order. The primary `group_id` (first
        // one) is still threaded through NewHost/HostUpdate so single-group
        // reads stay consistent; `set_host_groups` writes the full set below.
        let group_ids: Vec<i64> = self
            .groups
            .iter()
            .filter(|g| form.group_ids.contains(&g.id))
            .map(|g| g.id)
            .collect();
        let group_id = group_ids.first().copied();
        // Picker row 0 is "(inherit from group)" → None; rows 1..=len index
        // the identity list. Saving None restores inheritance on edits.
        let identity_id = form
            .identity_index
            .checked_sub(1)
            .and_then(|i| self.identities.get(i))
            .map(|i| i.id);
        let tags = parse_tags(&form.tags);
        let label = optional_field(&form.label);
        // Compared against what the store held when the form opened: prefilling
        // the field made "not empty" useless as a signal, and an emptied field
        // now means the secret should go.
        let host_pw_changed = form.password != form.password_original;
        let new_has_password = if host_pw_changed {
            !form.password.is_empty()
        } else {
            form.has_password
        };
        let username = optional_field(&form.username);
        let secret_lookup = optional_field(&form.secret_lookup);
        if let Some(Err(e)) = secret_lookup
            .as_deref()
            .map(crate::credentials::parse_secret_lookup)
        {
            self.host_notice = Some(format!("Secret lookup: {e}"));
            self.host_form = Some(form);
            return Ok(());
        }

        if form.metadata_only {
            let Some(id) = form.id else {
                self.mode = AppMode::Normal;
                return Ok(());
            };
            let saved_name = form.name.clone();
            let update = HostUpdate {
                label: Some(label),
                group_id: Some(group_id),
                identity_id: Some(identity_id),
                tags: Some(tags),
                has_password: Some(new_has_password),
                secret_lookup: Some(secret_lookup),
                username: Some(username.clone()),
                session_logging: Some(form.session_logging),
                ping: Some(form.ping),
                transport: Some(form.transport),
                ..Default::default()
            };
            if let Err(e) = self.update_host_with_secret(id, &update, host_pw_changed, &form) {
                self.host_notice = Some(format!("Not saved: {e:#}"));
                self.host_form = Some(form);
                return Ok(());
            }
            self.store.set_host_groups(id, &group_ids)?;
            self.mode = AppMode::Normal;
            self.reload_hosts()?;
            self.restore_selection_by_name(&saved_name);
            return Ok(());
        }

        let address = form.address.trim();
        // No alias typed: the host is called by its address.
        let name = match form.name.trim() {
            "" => address,
            n => n,
        };
        if address.is_empty() {
            self.host_notice = Some("Address is required".into());
            self.host_form = Some(form);
            return Ok(());
        }
        if let Some(problem) = hop_editor::proxy_jump_problem(&form.proxy_jump) {
            self.host_notice = Some(problem);
            self.host_form = Some(form);
            return Ok(());
        }
        // The store refuses these outright (issue #101); say so with the form
        // still open rather than letting a write error unwind the TUI.
        let option_like_field = [
            ("Name", name),
            ("Address", address),
            ("Username", form.username.trim()),
        ]
        .into_iter()
        .find(|(_, value)| crate::store::is_option_like(value))
        .map(|(field, _)| field);
        if let Some(field) = option_like_field {
            self.host_notice = Some(format!(
                "{field} cannot start with '-' — ssh would read it as an option, not a host"
            ));
            self.host_form = Some(form);
            return Ok(());
        }

        let user = form.username.trim();
        if let Some(problem) =
            crate::ssh::destination_problem(address, (!user.is_empty()).then_some(user))
        {
            self.host_notice = Some(problem);
            self.host_form = Some(form);
            return Ok(());
        }

        // An emptied port restores inheritance (None): the effective value
        // comes from the group chain, else the global default (22).
        let port: Option<u16> = if form.port.trim().is_empty() {
            None
        } else {
            match form.port.trim().parse() {
                Ok(p) if p > 0 => Some(p),
                _ => {
                    self.host_notice = Some("Port must be a positive number".into());
                    self.host_form = Some(form);
                    return Ok(());
                }
            }
        };

        let os_icon = os_icon_from_index(form.os_icon_index);
        let proxy_jump = optional_field(&form.proxy_jump);
        let remote_command = optional_field(&form.remote_command);

        // Avoid the `hosts.name` UNIQUE constraint (which would otherwise abort
        // the app): if the name is taken, fall back to `name-2`, `name-3`, …
        // An edit keeps its own current name via `exclude_id`.
        let unique_name = self.store.unique_host_name(name, form.id)?;
        if unique_name != name {
            self.host_notice = Some(format!(
                "Name '{name}' already exists \u{2014} saved as '{unique_name}'"
            ));
        }
        let name = unique_name.as_str();
        let saved_name = name.to_string();
        if let Some(id) = form.id {
            let update = HostUpdate {
                name: Some(name.to_string()),
                label: Some(label),
                address: Some(address.to_string()),
                port: Some(port),
                group_id: Some(group_id),
                identity_id: Some(identity_id),
                os_icon: Some(os_icon),
                tags: Some(tags),
                proxy_jump: Some(proxy_jump),
                forward_agent: Some(form.forward_agent),
                remote_command: Some(remote_command),
                has_password: Some(new_has_password),
                secret_lookup: Some(secret_lookup),
                username: Some(username),
                session_logging: Some(form.session_logging),
                ping: Some(form.ping),
                transport: Some(form.transport),
                ..Default::default()
            };
            if let Err(e) = self.update_host_with_secret(id, &update, host_pw_changed, &form) {
                self.host_notice = Some(format!("Not saved: {e:#}"));
                self.host_form = Some(form);
                return Ok(());
            }
            self.store.set_host_groups(id, &group_ids)?;
        } else {
            let created = self.store.create_host(&NewHost {
                name: name.to_string(),
                label,
                address: address.to_string(),
                port,
                group_id,
                identity_id,
                os_icon,
                tags,
                notes: None,
                proxy_jump,
                forward_agent: form.forward_agent,
                remote_command,
                source: HostSource::Launcher,
                has_password: new_has_password,
                secret_lookup,
                username,
                session_logging: form.session_logging,
                ping: form.ping,
                transport: form.transport,
            })?;
            self.store.set_host_groups(created.id, &group_ids)?;
            if host_pw_changed {
                if let Err(e) =
                    self.put_secret(&crate::credentials::host_key(created.id), &form.password)
                {
                    // The row must not claim a password the store does not hold.
                    if new_has_password {
                        self.store.update_host(
                            created.id,
                            &HostUpdate {
                                has_password: Some(false),
                                ..Default::default()
                            },
                        )?;
                    }
                    self.host_notice = Some(format!("Saved, but storing the password failed: {e}"));
                }
            }
        }

        self.mode = AppMode::Normal;
        self.reload_hosts()?;
        self.restore_selection_by_name(&saved_name);
        Ok(())
    }

    /// Update host `id`; with `secret_changed`, store the form's password (empty
    /// removes it) first and put the previous one back if the row update fails,
    /// so a rejected save never leaves the host with another secret.
    fn update_host_with_secret(
        &self,
        id: i64,
        update: &HostUpdate,
        secret_changed: bool,
        form: &HostFormEdit,
    ) -> Result<()> {
        let commit = || self.store.update_host(id, update).map(|_| ());
        if !secret_changed {
            return commit();
        }
        crate::credentials::change_secret_then(
            self.password_store.as_ref(),
            &crate::credentials::host_key(id),
            Some(form.password.as_str()).filter(|p| !p.is_empty()),
            commit,
        )
    }

    pub(crate) fn handle_key_host_form(&mut self, key: KeyEvent) -> Result<()> {
        let Some(form) = self.host_form.as_ref() else {
            return Ok(());
        };
        let field = form.field;

        // Reveal / copy act on the password field only, and are checked before the
        // field editor so a Ctrl chord cannot be typed into the value.
        if field == HostFormField::Password
            && (self.is_action(KeyAction::RevealSecret, &key)
                || self.is_action(KeyAction::CopySecret, &key))
        {
            let reveal = self.is_action(KeyAction::RevealSecret, &key);
            let secret = form.password.clone();
            if reveal {
                if let Some(form) = self.host_form.as_mut() {
                    form.password_revealed = true;
                }
            }
            self.host_notice = Some(crate::app::util::copy_secret_notice(&secret, "password"));
            return Ok(());
        }

        if self.handle_key_hop_editor(&key) {
            return Ok(());
        }

        match key.code {
            KeyCode::Esc => self.cancel_host_form()?,
            _ if self.is_save_key(&key) => self.save_host_form()?,
            // Single-step model: type straight into the active field.
            // Enter/Tab/Down advance; Enter on the LAST field saves the form
            // (a modifier-free save path; F2/Ctrl+S always work).
            KeyCode::Enter | KeyCode::Char(' ') if field == HostFormField::Group => {
                self.open_field_picker(PickerKind::Group)
            }
            KeyCode::Enter | KeyCode::Char(' ') if field == HostFormField::Identity => {
                self.open_field_picker(PickerKind::Identity)
            }
            KeyCode::Enter if field == HostFormField::OsIcon => self.save_host_form()?,
            KeyCode::Enter | KeyCode::Tab | KeyCode::Down if key.modifiers.is_empty() => {
                self.host_form_field_next();
            }
            KeyCode::BackTab | KeyCode::Up => self.host_form_field_prev(),
            KeyCode::Right if field.is_picker() || field.is_toggle() || field.is_tri_state() => {
                self.host_form_picker_scroll(1);
            }
            KeyCode::Left if field.is_picker() || field.is_toggle() || field.is_tri_state() => {
                self.host_form_picker_scroll(-1);
            }
            // Text fields: move the edit cursor within the field.
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                self.host_form_cursor_key(key.code)
            }
            KeyCode::Char(' ')
                if key.modifiers.is_empty()
                    && (field == HostFormField::ForwardAgent
                        || field == HostFormField::Transport
                        || field.is_tri_state()) =>
            {
                self.host_form_toggle();
            }
            KeyCode::Backspace => self.host_form_backspace(),
            // Readline-style bulk edits (Ctrl+U kills to start, Ctrl+W eats a
            // word) so a wrong password or user does not have to be deleted one
            // character at a time.
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.host_form_kill_to_start()
            }
            KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                self.host_form_kill_word()
            }
            KeyCode::Char(c)
                if (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && !c.is_control()
                    && !field.is_picker()
                    && !field.is_toggle()
                    && !field.is_tri_state() =>
            {
                self.host_form_insert(c);
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn host_form_field_next(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        // Walking away re-masks (see the identity form).
        form.password_revealed = false;
        self.hop_editor.picker = None;
        self.hop_editor.raw = None;
        form.field = form.field.next();
        form.cursor = text_input::char_len(form.active_field());
    }

    pub(crate) fn host_form_field_prev(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        // Walking away re-masks (see the identity form).
        form.password_revealed = false;
        self.hop_editor.picker = None;
        self.hop_editor.raw = None;
        form.field = form.field.prev();
        form.cursor = text_input::char_len(form.active_field());
    }

    pub(crate) fn host_form_toggle(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        if form.metadata_only && form.field.is_connection_field() {
            return;
        }
        if form.field == HostFormField::ForwardAgent {
            // inherit → on → off → inherit: clearing restores inheritance.
            form.forward_agent = match form.forward_agent {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) => None,
            };
            form.dirty = true;
        } else if form.field == HostFormField::Transport {
            // inherit → ssh → mosh → inherit.
            form.transport = match form.transport {
                None => Some(crate::session_transport::SessionTransport::Ssh),
                Some(crate::session_transport::SessionTransport::Ssh) => {
                    Some(crate::session_transport::SessionTransport::Mosh)
                }
                Some(crate::session_transport::SessionTransport::Mosh) => None,
            };
            form.dirty = true;
        } else if form.field == HostFormField::SessionLogging {
            form.session_logging = form.session_logging.next();
            form.dirty = true;
        } else if form.field == HostFormField::Ping {
            form.ping = form.ping.next();
            form.dirty = true;
        }
    }

    pub(crate) fn host_form_backspace(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        if form.metadata_only && form.field.is_connection_field() {
            return;
        }
        let c = form.cursor;
        if c == 0 {
            return;
        }
        // `None` = a picker, a toggle or the tri-state: nothing to delete.
        if let Some(v) = form.active_field_mut() {
            form.cursor = text_input::backspace_at(v, c);
            form.dirty = true;
        }
    }

    pub(crate) fn host_form_kill_to_start(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        if form.metadata_only && form.field.is_connection_field() {
            return;
        }
        let cursor = form.cursor;
        if cursor == 0 {
            return;
        }
        if let Some(v) = form.active_field_mut() {
            form.cursor = text_input::clear_before_cursor(v, cursor);
            form.dirty = true;
        }
    }

    pub(crate) fn host_form_kill_word(&mut self) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        if form.metadata_only && form.field.is_connection_field() {
            return;
        }
        let len_before = text_input::char_len(form.active_field());
        let cursor = form.cursor;
        if let Some(v) = form.active_field_mut() {
            form.cursor = text_input::delete_word_before(v, cursor);
        }
        if text_input::char_len(form.active_field()) != len_before {
            form.dirty = true;
        }
    }

    pub(crate) fn host_form_insert(&mut self, ch: char) {
        let Some(form) = self.host_form.as_mut() else {
            return;
        };
        if form.metadata_only && form.field.is_connection_field() {
            return;
        }
        let c = form.cursor;
        if let Some(v) = form.active_field_mut() {
            form.cursor = text_input::insert_at(v, c, ch);
            form.dirty = true;
        }
    }

    fn host_form_cursor_key(&mut self, code: KeyCode) {
        if let Some(form) = self.host_form.as_mut() {
            if code == KeyCode::Delete && form.metadata_only && form.field.is_connection_field() {
                return;
            }
            let mut cursor = form.cursor;
            let changed = form
                .active_field_mut()
                .and_then(|v| text_input::handle_cursor_key(code, v, &mut cursor));
            form.cursor = cursor;
            if changed == Some(true) {
                form.dirty = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::{host, test_app};

    #[test]
    fn save_refuses_spaces_and_shell_characters_in_address_and_username() {
        for (addr, user) in [
            ("a b.example", ""),
            ("h;id", ""),
            ("h$(id)", ""),
            ("h.example", "ro ot"),
            ("h.example", "u|x"),
        ] {
            let mut app = test_app(vec![("aa", host("aa"))]);
            app.enter_host_form(None, false).unwrap();
            let f = app.host_form.as_mut().unwrap();
            f.name = "new".into();
            f.address = addr.into();
            f.username = user.into();
            app.save_host_form().unwrap();
            assert!(app.host_form.is_some(), "{addr:?}/{user:?} must stay open");
            assert!(
                app.host_notice
                    .as_deref()
                    .unwrap()
                    .contains("not a valid host name"),
                "{addr:?}/{user:?}: {:?}",
                app.host_notice
            );
        }
    }
}
