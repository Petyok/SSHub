use super::*;

impl App {
    pub fn refresh_agent_info(&mut self) {
        let now = std::time::Instant::now();
        self.refresh_agent_info_with(now, crate::ssh::agent::detect_agent);
    }

    pub(crate) fn refresh_agent_info_with(
        &mut self,
        now: std::time::Instant,
        detect: impl FnOnce() -> crate::ssh::agent::AgentInfo,
    ) {
        if now.saturating_duration_since(self.agent_info_updated)
            > std::time::Duration::from_secs(30)
        {
            self.agent_info = Some(detect());
            self.agent_info_updated = now;
        }
    }

    pub(crate) fn switch_to_keys_tab(&mut self) -> Result<()> {
        self.active_tab = 3;
        self.reload_identities()?;
        self.agent_info_updated = std::time::Instant::now() - std::time::Duration::from_secs(60);
        self.refresh_agent_info();
        self.refresh_cert_statuses();
        Ok(())
    }

    /// Rebuild [`App::cert_statuses`] from the identities on disk plus the
    /// open form's typed path. Entries are keyed by the raw path string, so a
    /// renamed path cannot serve a stale snapshot; dropped paths fall out of
    /// the rebuilt map. Each entry costs up to four `ssh-keygen` runs, which
    /// is why this happens on tab entry/save/keystroke — never per frame.
    pub(crate) fn refresh_cert_statuses(&mut self) {
        let mut paths: Vec<(String, Option<std::path::PathBuf>, String)> = self
            .identities
            .iter()
            .filter_map(|identity| {
                identity.certificate.as_ref().map(|cert| {
                    // personal-only: keyring entry of a personal row
                    let secret = self
                        .stored_secret(&crate::credentials::identity_key(identity.personal_id()));
                    (
                        cert.to_string_lossy().into_owned(),
                        identity.private_key.clone(),
                        secret,
                    )
                })
            })
            .collect();
        if let Some(form) = self.identity_form.as_ref() {
            if !form.certificate.trim().is_empty() {
                let passphrase = form.password.clone();
                let key = if form.private_key.trim().is_empty() {
                    None
                } else {
                    Some(std::path::PathBuf::from(&form.private_key))
                };
                paths.push((form.certificate.clone(), key, passphrase));
            }
            self.cert_probed_path = form.certificate.clone();
        }
        let mut fresh = std::collections::HashMap::new();
        for (raw, key, passphrase) in &paths {
            if raw.trim().is_empty() {
                continue;
            }
            let pass = if passphrase.is_empty() {
                None
            } else {
                Some(passphrase.as_str())
            };
            let status =
                crate::ssh::cert::status_for(std::path::Path::new(raw), key.as_deref(), pass);
            fresh.insert(raw.clone(), status);
        }
        self.cert_statuses = fresh;
    }

    pub(crate) fn remove_selected_from_agent(&mut self) -> Result<()> {
        let Some(identity) = self.selected_identity().cloned() else {
            return Ok(());
        };
        let Some(ref key_path) = identity.private_key else {
            self.identity_notice = Some("No private key path set".into());
            return Ok(());
        };
        let name = identity.name.clone();
        match crate::ssh::agent::remove_key(&key_path.to_string_lossy()) {
            Ok(()) => {
                self.identity_notice = Some(format!("Removed {} from agent", name));
                let _ = self.store.log_auth_event(
                    &name,
                    None,
                    "agent",
                    "ok",
                    &format!("key removed from agent: {}", key_path.to_string_lossy()),
                    None,
                );
                self.agent_info = None;
                self.agent_info_updated =
                    std::time::Instant::now() - std::time::Duration::from_secs(60);
                self.refresh_agent_info();
            }
            Err(e) => {
                self.identity_notice = Some(format!("Failed: {e:#}"));
                let _ = self.store.log_auth_event(
                    &name,
                    None,
                    "agent",
                    "fail",
                    &format!("remove from agent failed: {e:#}"),
                    None,
                );
            }
        }
        Ok(())
    }

    pub(crate) fn add_selected_to_agent(&mut self) -> Result<()> {
        let Some(identity) = self.selected_identity().cloned() else {
            return Ok(());
        };
        let Some(ref key_path) = identity.private_key else {
            self.identity_notice = Some("No private key path set".into());
            return Ok(());
        };
        let name = identity.name.clone();
        let cert_path = identity.certificate.clone();
        // personal-only: keyring entry of a personal row
        let secret = self.stored_secret(&crate::credentials::identity_key(identity.personal_id()));
        let secret = Some(secret.as_str()).filter(|s| !s.is_empty());
        // Fresh check at action time: the cached snapshot may predate a cert
        // rotation on disk, and a stale "valid" must not bless a new file.
        let mismatch = cert_path.as_ref().is_some_and(|cert| {
            crate::ssh::cert::check_key_match(cert, key_path, secret)
                == crate::ssh::cert::KeyMatch::Mismatch
        });
        let cert_arg = cert_path
            .as_deref()
            .map(|p| crate::ssh::expand_tilde(&p.to_string_lossy()))
            .map(|p| p.to_string_lossy().into_owned());
        let key_arg = crate::ssh::expand_tilde(&key_path.to_string_lossy());
        match crate::ssh::agent::add_key_with_cert(
            &key_arg.to_string_lossy(),
            cert_arg.as_deref(),
            secret,
        ) {
            Ok(()) => {
                self.identity_notice = Some(if mismatch {
                    format!("Added {name} to agent — certificate does not match the key!")
                } else {
                    format!("Added {name} to agent")
                });
                let _ = self.store.log_auth_event(
                    &name,
                    None,
                    "agent",
                    "launched",
                    &format!("key added to agent: {}", key_path.to_string_lossy()),
                    None,
                );
                self.agent_info = None;
                self.agent_info_updated =
                    std::time::Instant::now() - std::time::Duration::from_secs(60);
                self.refresh_agent_info();
            }
            Err(e) => {
                self.identity_notice = Some(format!("Failed: {e:#}"));
                let _ = self.store.log_auth_event(
                    &name,
                    None,
                    "agent",
                    "fail",
                    &format!("add to agent failed: {e:#}"),
                    None,
                );
            }
        }
        Ok(())
    }

    pub(crate) fn handle_key_identity_form(&mut self, key: KeyEvent) -> Result<()> {
        let Some(form) = self.identity_form.as_ref() else {
            return Ok(());
        };
        let field = form.field;

        // Reveal / copy act on the passphrase field only, and are checked before
        // the field editor so a Ctrl chord cannot be typed into the value.
        if field == IdentityFormField::Password
            && (self.is_action(KeyAction::RevealSecret, &key)
                || self.is_action(KeyAction::CopySecret, &key))
        {
            let reveal = self.is_action(KeyAction::RevealSecret, &key);
            let secret = form.password.clone();
            if reveal {
                if let Some(form) = self.identity_form.as_mut() {
                    form.password_revealed = true;
                }
            }
            self.identity_notice =
                Some(crate::app::util::copy_secret_notice(&secret, "passphrase"));
            return Ok(());
        }

        match key.code {
            KeyCode::Esc => self.cancel_identity_form()?,
            _ if self.is_save_key(&key) => self.save_identity_form()?,
            // Single-step model: Enter on the last field saves.
            KeyCode::Enter if field == IdentityFormField::Password => {
                self.save_identity_form()?;
            }
            KeyCode::Enter | KeyCode::Tab | KeyCode::Down if key.modifiers.is_empty() => {
                self.identity_form_field_next();
            }
            KeyCode::BackTab | KeyCode::Up => self.identity_form_field_prev(),
            KeyCode::Backspace => self.identity_form_backspace(),
            // Readline-style bulk edits: Ctrl+U kills to the field start,
            // Ctrl+W eats one word back — a wrong passphrase must not have to
            // be deleted character by character.
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.identity_form_kill_to_start()
            }
            KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
                self.identity_form_kill_word()
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                self.identity_form_cursor_key(key.code)
            }
            KeyCode::Char(c)
                if (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && !c.is_control() =>
            {
                self.identity_form_insert(c);
            }
            _ => {}
        }
        // Live cert detail while the path is edited: only a *changed* path
        // re-runs ssh-keygen (see `cert_probed_path`), so typing stays free
        // and the form still reflects renames, pastes and deletions.
        let probe = self
            .identity_form
            .as_ref()
            .map(|form| form.certificate.clone())
            .unwrap_or_default();
        if probe != self.cert_probed_path {
            self.refresh_cert_statuses();
        }
        Ok(())
    }

    pub fn reload_identities(&mut self) -> Result<()> {
        let selected_name = self
            .identities
            .get(self.identity_selected)
            .map(|i| i.name.clone());
        self.identities = self.store.list_identities()?;
        if let Some(name) = selected_name {
            if let Some(pos) = self.identities.iter().position(|i| i.name == name) {
                self.identity_selected = pos;
            } else {
                self.clamp_identity_selected();
            }
        } else {
            self.clamp_identity_selected();
        }
        self.snap_identity_selection();
        Ok(())
    }

    pub(crate) fn enter_identity_form(&mut self, existing: Option<&Identity>) -> Result<()> {
        let form = if let Some(identity) = existing {
            let (stored, secret_readable) =
                // personal-only: keyring entry of a personal row
                self.stored_secret_checked(&crate::credentials::identity_key(identity.personal_id()));
            if !secret_readable {
                self.host_notice = Some(
                    "Could not read the stored passphrase from your credential store —                      the field is blank, and nothing is changed unless you type one"
                        .into(),
                );
            }

            IdentityFormEdit {
                id: Some(identity.id),
                name: identity.name.clone(),
                username: identity.username.clone().unwrap_or_default(),
                private_key: identity
                    .private_key
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                certificate: identity
                    .certificate
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                password: stored.clone(),
                password_original: stored,
                has_password: identity.has_password,
                password_revealed: false,
                pasted_key: None,
                field: IdentityFormField::Name,
                cursor: text_input::char_len(&identity.name),
                editing: true,
                edit_snapshot: String::new(),
                dirty: false,
            }
        } else {
            IdentityFormEdit {
                id: None,
                name: String::new(),
                username: String::new(),
                private_key: String::new(),
                certificate: String::new(),
                password: String::new(),
                password_original: String::new(),
                has_password: false,
                password_revealed: false,
                pasted_key: None,
                field: IdentityFormField::Name,
                cursor: 0,
                editing: true,
                edit_snapshot: String::new(),
                dirty: false,
            }
        };
        self.identity_form = Some(form);
        self.mode = AppMode::IdentityForm;
        // Prefilled cert path (edit flow) gets its detail line immediately.
        self.refresh_cert_statuses();
        Ok(())
    }

    pub(crate) fn edit_selected_identity(&mut self) -> Result<()> {
        let Some(identity) = self.selected_identity().cloned() else {
            self.identity_notice = Some("No identity selected.".into());
            return Ok(());
        };
        self.enter_identity_form(Some(&identity))
    }

    pub(crate) fn delete_selected_identity(&mut self) -> Result<()> {
        let Some(identity) = self.selected_identity().cloned() else {
            return Ok(());
        };
        self.pending_delete = Some(PendingDelete::Identity {
            id: identity.id,
            name: identity.name.clone(),
        });
        self.mode = AppMode::ConfirmDelete;
        Ok(())
    }

    pub(crate) fn cancel_identity_form(&mut self) -> Result<()> {
        if self.identity_form.as_ref().is_some_and(|f| f.dirty) {
            self.mode = AppMode::ConfirmDiscard;
        } else {
            self.discard_identity_form()?;
        }
        Ok(())
    }

    pub(crate) fn discard_identity_form(&mut self) -> Result<()> {
        self.identity_form = None;
        self.mode = AppMode::Normal;
        Ok(())
    }

    pub(crate) fn save_identity_form(&mut self) -> Result<()> {
        let Some(form) = self.identity_form.take() else {
            self.mode = AppMode::Normal;
            return Ok(());
        };

        // Empty name: fall back to the key file's stem, then the username.
        let key_stem = std::path::Path::new(form.private_key.trim())
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|_| form.pasted_key.is_none());
        let name = [
            Some(form.name.trim().to_string()),
            key_stem,
            Some(form.username.trim().to_string()),
        ]
        .into_iter()
        .flatten()
        .find(|n| !n.is_empty())
        .unwrap_or_default();
        if name.is_empty() {
            self.identity_notice =
                Some("Identity name is required (or set a private key path or username)".into());
            self.identity_form = Some(form);
            return Ok(());
        }
        let name = name.as_str();

        let username = optional_field(&form.username);
        let private_key = if let Some(blob) = form.pasted_key.as_deref() {
            match crate::ssh::write_key_material(name, blob) {
                Ok(path) => Some(path),
                Err(e) => {
                    self.identity_notice = Some(format!("Could not write key file: {e}"));
                    self.identity_form = Some(form);
                    return Ok(());
                }
            }
        } else {
            optional_path(&form.private_key)
        };
        let certificate = optional_path(&form.certificate);

        // If the key is passphrase-protected, require (and verify) the
        // passphrase before saving — otherwise auto-auth would silently fail
        // later. Skip when a passphrase is already stored (has_password).
        if let Some(ref key_path) = private_key {
            let expanded = crate::ssh::expand_tilde(&key_path.to_string_lossy());
            if form.password.is_empty() && !form.has_password {
                if crate::ssh::key_is_encrypted(&expanded) == Some(true) {
                    self.identity_notice =
                        Some("This key is passphrase-protected — enter its passphrase".into());
                    let mut form = form;
                    form.field = IdentityFormField::Password;
                    form.cursor = 0;
                    self.identity_form = Some(form);
                    return Ok(());
                }
            } else if !form.password.is_empty()
                && crate::ssh::passphrase_matches(&expanded, &form.password) == Some(false)
            {
                self.identity_notice = Some("Passphrase does not match this key".into());
                self.identity_form = Some(form);
                return Ok(());
            }
        }

        // See the host form: compared against what the store held on open, so an
        // emptied field removes the passphrase instead of silently keeping it.
        let password_changed = form.password != form.password_original;
        let new_has_password = if password_changed {
            !form.password.is_empty()
        } else {
            form.has_password
        };

        if let Some(id) = form.id {
            let key_before = self.store.get_identity(id)?.and_then(|i| i.private_key);
            if password_changed {
                if let Err(e) =
                    // personal-only: keyring entry of a personal row
                    self.put_secret(
                        &crate::credentials::identity_key(
                            crate::credentials::PersonalIdentityId::from_row(id),
                        ),
                        &form.password,
                    )
                {
                    self.identity_notice =
                        Some(format!("Saved, but storing the passphrase failed: {e}"));
                }
            }
            self.store.update_identity(
                id,
                &IdentityUpdate {
                    name: Some(name.to_string()),
                    username: Some(username),
                    private_key: Some(private_key),
                    certificate: Some(certificate),
                    has_password: Some(new_has_password),
                    ..Default::default()
                },
            )?;
            if key_before != self.store.get_identity(id)?.and_then(|i| i.private_key) {
                self.replicate_identity_key(crate::credentials::PersonalIdentityId::from_row(id));
            }
        } else {
            let sort_order = self.identities.len() as i32;
            let created = self.store.create_identity(&NewIdentity {
                name: name.to_string(),
                username,
                private_key,
                certificate,
                sort_order,
                has_password: new_has_password,
            })?;
            if password_changed {
                if let Err(e) = self.password_store.set(
                    // personal-only: keyring entry of a personal row
                    &crate::credentials::identity_key(created.personal_id()),
                    &form.password,
                ) {
                    self.identity_notice =
                        Some(format!("Saved, but storing the passphrase failed: {e}"));
                }
            }
            self.replicate_identity_key(created.personal_id());
        }

        self.mode = AppMode::Normal;
        self.reload_identities()?;
        self.refresh_cert_statuses();
        if let Some(pos) = self.identities.iter().position(|i| i.name == name) {
            self.identity_selected = pos;
        }
        self.snap_identity_selection();
        Ok(())
    }

    pub(crate) fn identity_form_field_next(&mut self) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        // Walking away re-masks: a form left open should not sit there with a
        // plaintext secret on screen.
        form.password_revealed = false;
        form.field = form.field.next();
        form.cursor = text_input::char_len(form.active_field());
    }

    pub(crate) fn identity_form_field_prev(&mut self) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        // Walking away re-masks: a form left open should not sit there with a
        // plaintext secret on screen.
        form.password_revealed = false;
        form.field = form.field.prev();
        form.cursor = text_input::char_len(form.active_field());
    }

    pub(crate) fn identity_form_backspace(&mut self) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        if form.field == IdentityFormField::PrivateKey && form.pasted_key.is_some() {
            // One backspace discards the pasted blob entirely.
            form.pasted_key = None;
            form.private_key.clear();
            form.cursor = 0;
            return;
        }
        let c = form.cursor;
        if c > 0 {
            form.cursor = text_input::backspace_at(form.active_field_mut(), c);
            form.dirty = true;
        }
    }

    /// Ctrl+U: kill everything before the cursor — one chord wipes a whole
    /// wrong passphrase instead of holding backspace.
    pub(crate) fn identity_form_kill_to_start(&mut self) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        // A pasted key blob goes wholesale (mirrors the backspace guard).
        form.clear_pasted_key_marker();
        let cursor = form.cursor;
        if cursor > 0 {
            form.cursor = text_input::clear_before_cursor(form.active_field_mut(), cursor);
            form.dirty = true;
        }
    }

    /// Ctrl+W: delete the word before the cursor.
    pub(crate) fn identity_form_kill_word(&mut self) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        form.clear_pasted_key_marker();
        let len_before = text_input::char_len(form.active_field());
        let cursor = form.cursor;
        form.cursor = text_input::delete_word_before(form.active_field_mut(), cursor);
        if text_input::char_len(form.active_field()) != len_before {
            form.dirty = true;
        }
    }

    pub(crate) fn identity_form_insert(&mut self, ch: char) {
        let Some(form) = self.identity_form.as_mut() else {
            return;
        };
        form.clear_pasted_key_marker();
        let c = form.cursor;
        form.cursor = text_input::insert_at(form.active_field_mut(), c, ch);
        form.dirty = true;
    }

    fn identity_form_cursor_key(&mut self, code: KeyCode) {
        if let Some(form) = self.identity_form.as_mut() {
            // Mirror the backspace guard: one Delete on a pasted key blob discards
            // it whole, rather than mangling the placeholder char-by-char.
            if code == KeyCode::Delete
                && form.field == IdentityFormField::PrivateKey
                && form.pasted_key.is_some()
            {
                form.pasted_key = None;
                form.private_key.clear();
                form.cursor = 0;
                return;
            }
            let mut cursor = form.cursor;
            let changed = text_input::handle_cursor_key(code, form.active_field_mut(), &mut cursor);
            form.cursor = cursor;
            if changed == Some(true) {
                form.dirty = true;
            }
        }
    }

    /// Columns in the identities grid — the exact value the renderer uses.
    pub(crate) fn identity_cards_per_row(&self) -> i32 {
        let inner_w = crate::tui::screens::keys::inner_width(self.terminal_area.width);
        crate::tui::screens::keys::resolve_columns(inner_w, self.config.appearance.identity_columns)
            as i32
    }

    /// Change how many columns the identities grid shows (`delta` +1/-1),
    /// clamped to what fits, and persist it.
    pub(crate) fn adjust_identity_columns(&mut self, delta: i32) {
        let inner_w = crate::tui::screens::keys::inner_width(self.terminal_area.width);
        let max = crate::tui::screens::keys::max_columns(inner_w) as i32;
        // Start from the currently-shown count so +/- feels direct even when
        // the stored preference is 0 (auto).
        let current = self.identity_cards_per_row();
        let next = (current + delta).clamp(1, max);
        self.config.appearance.identity_columns = next as usize;
        self.save_config_quietly();
        self.identity_notice = Some(format!("Identity columns: {next}"));
    }

    /// `identities` indices the Identities tab shows: all of them, or those
    /// whose name, user or key/certificate path fuzzy-match the filter.
    pub fn identity_view(&self) -> Vec<usize> {
        if self.identity_filter.is_empty() {
            return (0..self.identities.len()).collect();
        }
        let items: Vec<Vec<String>> = self
            .identities
            .iter()
            .map(|i| {
                let path = |p: &Option<std::path::PathBuf>| {
                    p.as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                vec![
                    i.name.clone(),
                    i.username.clone().unwrap_or_default(),
                    path(&i.private_key),
                    path(&i.certificate),
                ]
            })
            .collect();
        crate::search::fuzzy_indices(&self.identity_filter, &items)
    }

    /// Keep `identity_selected` on a visible card after the filter changed.
    pub(crate) fn snap_identity_selection(&mut self) {
        let view = self.identity_view();
        if !view.contains(&self.identity_selected) {
            self.identity_selected = view.first().copied().unwrap_or(0);
        }
    }

    /// Keystrokes while the filter bar has focus. Enter keeps the filter, Esc
    /// drops it.
    pub(crate) fn handle_key_identity_filter(&mut self, key: KeyEvent) {
        match key.code {
            _ if self.is_action(KeyAction::Cancel, &key) => {
                self.identity_filter.clear();
                self.list_filter_editing = false;
            }
            _ if self.is_action(KeyAction::Connect, &key) => self.list_filter_editing = false,
            KeyCode::Char(c)
                if (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && !c.is_control() =>
            {
                self.identity_filter.push(c);
            }
            KeyCode::Backspace => {
                self.identity_filter.pop();
            }
            KeyCode::Up => self.move_identity_grid(-1, 0),
            KeyCode::Down => self.move_identity_grid(1, 0),
            KeyCode::Left => self.move_identity_grid(0, -1),
            KeyCode::Right => self.move_identity_grid(0, 1),
            _ => {}
        }
        self.snap_identity_selection();
    }

    /// Grid move over the visible cards: `dr` rows down/up, `dc` columns
    /// right/left. Left/right never wrap across rows so navigation stays
    /// predictable.
    pub(crate) fn move_identity_grid(&mut self, dr: i32, dc: i32) {
        let view = self.identity_view();
        if view.is_empty() {
            return;
        }
        let cpr = self.identity_cards_per_row();
        let len = view.len() as i32;
        let cur = view
            .iter()
            .position(|&i| i == self.identity_selected)
            .unwrap_or(0) as i32;
        let mut next = cur;
        if dc != 0 {
            let target_col = cur % cpr + dc;
            if target_col >= 0 && target_col < cpr {
                next = cur + dc;
            }
        } else if dr != 0 {
            next = cur + dr * cpr;
            // Moving down past the end: drop onto the (shorter) last row's card.
            if dr > 0 && next >= len && cur < len - 1 {
                next = len - 1;
            }
        }
        if next >= 0 && next < len {
            self.identity_selected = view[next as usize];
        }
    }

    /// Mouse wheel: one visible card forward or back, rows wrapping freely.
    pub(crate) fn step_identity_selection(&mut self, delta: i32) {
        let view = self.identity_view();
        if view.is_empty() {
            return;
        }
        let pos = view
            .iter()
            .position(|&i| i == self.identity_selected)
            .unwrap_or(0) as i32;
        self.identity_selected = view[(pos + delta).clamp(0, view.len() as i32 - 1) as usize];
    }

    pub(crate) fn clamp_identity_selected(&mut self) {
        if self.identities.is_empty() {
            self.identity_selected = 0;
        } else if self.identity_selected >= self.identities.len() {
            self.identity_selected = self.identities.len() - 1;
        }
        self.snap_identity_selection();
    }

    /// The selected identity, or `None` when the filter hides it (or hides
    /// every card), so no action can reach a card the user cannot see.
    pub fn selected_identity(&self) -> Option<&Identity> {
        self.identity_view()
            .contains(&self.identity_selected)
            .then(|| self.identities.get(self.identity_selected))
            .flatten()
    }
}
