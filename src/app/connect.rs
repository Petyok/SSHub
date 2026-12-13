use super::*;

impl App {
    /// Launch SSH for the currently selected host and record last-connected time.
    pub fn connect_selected(&mut self) -> Result<()> {
        let Some(entry) = self.selected_entry().cloned() else {
            return Ok(());
        };
        self.connect_host_entry(entry)
    }

    /// Launch SSH for a host by index in [`App::hosts`].
    pub fn connect_host_at(&mut self, host_idx: usize) -> Result<()> {
        let Some(entry) = self.hosts.get(host_idx).cloned() else {
            return Ok(());
        };
        self.connect_host_entry(entry)
    }

    pub(crate) fn connect_host_entry(&mut self, entry: HostEntry) -> Result<()> {
        // Start each connection with a clean per-host log so a fresh command
        // line and its handshake aren't mixed with a previous attempt's.
        self.ssh_log.retain(|e| e.host_name != entry.name());

        // Resolve group-inherited defaults first: the credential decision must
        // see a group-level identity's passphrase, and the argv must use the
        // effective port/ProxyJump/transport/forwarding — not just the stored
        // host row. A host-level credential is sent at `password:`-style
        // prompts; an identity-level credential at `Enter passphrase for …`.
        // The interactive askpass channel delivers it only to its prompt class.
        let resolved = match entry.managed() {
            Some(m) => match self.store.resolve_connection(m) {
                Ok(r) => Some(r),
                Err(e) => {
                    // A stored ProxyJump hop ssh must not be handed: tell the
                    // user, never unwind the event loop.
                    self.host_notice = Some(format!("{}: {e:#}", entry.name()));
                    return Ok(());
                }
            },
            None => None,
        };
        let effective_identity = resolved.as_ref().and_then(|r| r.identity.as_ref());
        let (pending_secret, credential_diag): (Option<crate::session::PendingSecret>, String) =
            resolve_pending_secret(&entry, effective_identity, self.password_store.as_ref());

        let ssh_config = self.ssh_config_path();
        // Interactive SSH asks the TUI before trusting a new host key. The
        // argv itself comes from the resolved (group-inherited) connection
        // when the entry is a managed host.
        let base_argv = match (entry.managed(), resolved.as_ref()) {
            (Some(m), Some(r)) => resolved_session_argv(m, r, &ssh_config),
            _ => session_argv_for_entry(&entry, &ssh_config),
        };
        let session_argv = prepare_session_connect_argv(base_argv, pending_secret.is_some());

        // Surface the credential decision so it's visible in the SSH log
        // panel after the session ends.
        {
            let level = if pending_secret.is_some() {
                crate::ssh::probe::LogLevel::Success
            } else {
                crate::ssh::probe::LogLevel::Info
            };
            self.push_ssh_log(crate::ssh::probe::SshLogEntry {
                host_name: entry.name().to_string(),
                line: credential_diag,
                level,
                timestamp: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
            });
        }

        // Pre-validate: check that the first command binary exists on PATH
        if let Some(first_cmd) = session_argv.first() {
            if std::process::Command::new("which")
                .arg(first_cmd)
                .output()
                .map(|o| !o.status.success())
                .unwrap_or(true)
            {
                let msg = format!(
                    "Command not found: '{}'. Check your PATH or install it.",
                    first_cmd
                );
                self.push_ssh_log(crate::ssh::probe::SshLogEntry {
                    host_name: entry.name().to_string(),
                    line: msg.clone(),
                    level: crate::ssh::probe::LogLevel::Error,
                    timestamp: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64,
                });
                self.host_notice = Some(msg);
                return Ok(());
            }
        }

        // Log the actual command being run to ssh_log
        let now_ts_val = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.push_ssh_log(crate::ssh::probe::SshLogEntry {
            host_name: entry.name().to_string(),
            // A startup command carries a newline (`keep_login_shell`); the
            // log is one line, and the panel would drop the break unseen.
            line: format!("$ {}", session_argv.join(" ").replace('\n', "\\n")),
            level: crate::ssh::probe::LogLevel::Success,
            timestamp: now_ts_val,
        });

        // Log auth event based on launch result
        {
            let host_name = entry.name().to_string();
            let username = entry.managed().and_then(|m| {
                m.username
                    .as_deref()
                    .or_else(|| m.identity.as_ref().and_then(|i| i.username.as_deref()))
            });
            // The effective jump (own, group default), not just the own field.
            let via = resolved
                .as_ref()
                .and_then(|r| r.proxy_jump.as_deref())
                .or_else(|| entry.managed().and_then(|m| m.proxy_jump.as_deref()))
                .unwrap_or("direct");
            // Spawn an embedded PTY session in-process. No external terminal.
            let display_name = entry.name().to_string();
            let meta = match (entry.managed(), resolved.as_ref()) {
                (Some(m), Some(r)) => session_meta_for_resolved(m, r),
                _ => session_meta_for_entry(&entry),
            };
            let config = crate::session::SessionConfig {
                hops: Vec::new(),
                argv: session_argv.clone(),
                display_name,
                meta,
                pending_secret: pending_secret.clone(),
                key_push_identity: None,
                host_name: entry.name().to_string(),
            };

            let log_enabled = crate::session_log::effective_enabled(
                self.config.session_logging.enabled,
                entry.session_logging_override(),
            );

            // Spawned at the grid of the pane it lands in, so the remote starts
            // at the right size instead of hearing a SIGWINCH next frame.
            let grid = self.new_session_grid();
            match crate::session::Session::spawn(config, grid, None) {
                Ok(mut session) => {
                    if let Some(auth) = session.auth.as_mut() {
                        auth.host_id = entry.managed_id();
                        // The identity whose passphrase was looked up above,
                        // group-inherited included: a remembered one lands there.
                        // A keyless identity's secret is a shared login password,
                        // never a key passphrase: it is no passphrase target.
                        auth.identity_id = effective_identity
                            .filter(|i| i.private_key.is_some())
                            .map(|i| i.id);
                        // The jump hosts' own saved credentials: a hop that asks
                        // for its password gets that host's, never this one's.
                        if let Some(jump) = resolved.as_ref().and_then(|r| r.proxy_jump.as_deref())
                        {
                            auth.hops =
                                hop_specs(&self.store, &self.hosts, jump, jump_is_expanded(&entry))
                                    .into_iter()
                                    .map(|s| s.lazy(self.password_store.clone()))
                                    .collect();
                        }
                    }
                    let mut log_path = None;
                    if log_enabled {
                        match self.runtime_data_dir() {
                            Some(data_dir) => {
                                let cfg = &self.config.session_logging;
                                match crate::session_log::SessionLogWriter::open(
                                    &data_dir,
                                    &host_name,
                                    entry.managed_id(),
                                    cfg.max_file_bytes,
                                    cfg.retention_files,
                                ) {
                                    Ok(w) => {
                                        log_path = Some(w.host_dir().display().to_string());
                                        session.set_log(w);
                                    }
                                    Err(e) => {
                                        self.host_notice =
                                            Some(format!("Session logging unavailable: {e:#}"));
                                    }
                                }
                            }
                            None => {
                                self.host_notice =
                                    Some("Session logging unavailable: no data dir".into());
                            }
                        }
                    }
                    self.sessions.push(session);
                    self.active_session = Some(self.sessions.len() - 1);
                    self.mode = AppMode::Connecting;
                    // Slide the full-screen session view in from the right (#35).
                    if self.motion_enabled() {
                        self.session_enter_at = Some(std::time::Instant::now());
                    }
                    let _ = self.store.log_auth_event(
                        &host_name,
                        username,
                        via,
                        "launched",
                        "session started",
                        log_path.as_deref(),
                    );
                }
                Err(e) => {
                    let err_msg = format!("Session spawn failed: {e:#}");
                    let _ = self
                        .store
                        .log_auth_event(&host_name, username, via, "fail", &err_msg, None);
                    self.push_ssh_log(crate::ssh::probe::SshLogEntry {
                        host_name: host_name.clone(),
                        line: err_msg.clone(),
                        level: crate::ssh::probe::LogLevel::Error,
                        timestamp: now_ts_val,
                    });
                    self.host_notice = Some(err_msg);
                    return Ok(());
                }
            }
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if let Some(id) = entry.managed_id() {
            self.store.set_host_last_connected(id, timestamp)?;
            if let Some(idx) = self.hosts.iter().position(|e| e.managed_id() == Some(id)) {
                if let HostEntry::Managed(m) = &mut self.hosts[idx] {
                    m.last_connected = Some(timestamp);
                }
            }
        } else {
            self.metadata.set_last_connected(entry.name(), timestamp)?;
            if let Some(idx) = self.hosts.iter().position(|e| e.name() == entry.name()) {
                if let Some((_, meta)) = self.hosts[idx].legacy_mut() {
                    meta.last_connected = Some(timestamp);
                }
            }
        }

        // Force-refresh auth cache immediately after logging the event
        self.auth_cache_updated = std::time::Instant::now() - std::time::Duration::from_secs(60);
        self.refresh_auth_cache();

        // Kick off a background OS auto-detect probe for managed hosts whose
        // os_icon is still empty. Only Managed hosts carry a stable host_id;
        // Legacy/ssh_config hosts are skipped. Guarded by the inflight set so a
        // rapid re-connect doesn't spawn duplicate probes.
        if let Some(m) = entry.managed() {
            let empty = m.os_icon.as_deref().is_none_or(|s| s.is_empty());
            if empty && !self.os_detect_inflight.contains(&m.id) {
                if let Some(tx) = self.os_detect_tx.as_ref() {
                    // Already resolved above: a second lookup would raise a
                    // second Secret Service confirm prompt for a #142 host.
                    let secret = pending_secret.clone();
                    let argv = match resolved.as_ref() {
                        Some(r) => resolved_session_argv(m, r, &ssh_config),
                        None => ssh_argv_for_entry(&entry, &ssh_config),
                    };
                    if tx
                        .send(crate::osinfo::OsDetectCmd {
                            host_id: m.id,
                            argv,
                            secret,
                        })
                        .is_ok()
                    {
                        self.os_detect_inflight.insert(m.id);
                    }
                }
            }
        }

        Ok(())
    }

    /// Apply a background OS auto-detect result: clear the inflight marker so
    /// a failed probe is retried on the next connect; on success persist the
    /// detected os_icon and reload hosts so the UI reflects it.
    pub fn apply_os_detect(&mut self, ev: crate::osinfo::OsDetectEvent) -> Result<()> {
        let (host_id, os) = match ev {
            crate::osinfo::OsDetectEvent::Detected { host_id, os } => (host_id, os),
            crate::osinfo::OsDetectEvent::Failed { host_id } => {
                self.os_detect_inflight.remove(&host_id);
                return Ok(());
            }
        };
        self.store.update_host(
            host_id,
            &crate::store::HostUpdate {
                os_icon: Some(Some(os)),
                ..Default::default()
            },
        )?;
        self.os_detect_inflight.remove(&host_id);
        self.reload_hosts()?;
        Ok(())
    }
}
