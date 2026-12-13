use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};

use super::migrate::now_ts;
use super::types::{
    AuthEvent, DeleteHostOutcome, HostGroup, HostGroupUpdate, HostSource, HostUpdate, ManagedHost,
    NewHost, NewHostGroup, SshConfigHostImport, UpsertSshConfigOutcome,
};
use super::LauncherStore;
use crate::session_log::SessionLoggingOverride;
use crate::session_transport::SessionTransport;

impl LauncherStore {
    // --- host groups ---

    pub fn create_group(&self, group: &NewHostGroup) -> Result<HostGroup> {
        self.with_conn(|conn| create_group_on(conn, group))
    }

    pub fn get_group(&self, id: i64) -> Result<Option<HostGroup>> {
        self.with_conn(|conn| get_group_on(conn, id))
    }

    pub fn list_groups(&self) -> Result<Vec<HostGroup>> {
        let flat: Vec<HostGroup> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, sort_order, default_identity_id, default_username,
                        default_port, default_proxy_jump, default_transport,
                        default_forward_agent, parent_id, reserved
                 FROM host_groups ORDER BY sort_order, name",
            )?;
            let rows = stmt.query_map([], row_to_group)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })?;
        // Return in tree (depth-first) order: each parent is immediately
        // followed by its children, siblings keeping their sort order. This
        // makes flat consumers (the group-manage list + its selection index)
        // line up with the nesting shown in the host tree.
        Ok(tree_ordered_groups(flat))
    }

    pub fn update_group(&self, id: i64, update: &HostGroupUpdate) -> Result<Option<HostGroup>> {
        let current = match self.get_group(id)? {
            Some(v) => v,
            None => return Ok(None),
        };

        // Reserved groups (Favorites) are app-managed: refuse renames as a no-op
        // (returns the group unchanged rather than erroring).
        if current.reserved && update.name.is_some() {
            return Ok(Some(current));
        }

        let name = update.name.as_ref().unwrap_or(&current.name);
        let sort_order = update.sort_order.unwrap_or(current.sort_order);
        let default_identity_id = update
            .default_identity_id
            .unwrap_or(current.default_identity_id);
        let default_username = update
            .default_username
            .clone()
            .unwrap_or(current.default_username);
        let default_port = update.default_port.unwrap_or(current.default_port);
        let default_proxy_jump = update
            .default_proxy_jump
            .clone()
            .unwrap_or(current.default_proxy_jump);
        let default_transport = update
            .default_transport
            .unwrap_or(current.default_transport);
        let default_forward_agent = update
            .default_forward_agent
            .unwrap_or(current.default_forward_agent);
        let parent_id = update.parent_id.unwrap_or(current.parent_id);

        self.with_conn(|conn| {
            conn.execute(
                "UPDATE host_groups
                 SET name = ?1, sort_order = ?2, default_identity_id = ?3, parent_id = ?4,
                     default_username = ?5, default_port = ?6, default_proxy_jump = ?7,
                     default_transport = ?8, default_forward_agent = ?9
                 WHERE id = ?10",
                params![
                    name,
                    sort_order,
                    default_identity_id,
                    parent_id,
                    default_username,
                    default_port.map(i64::from),
                    default_proxy_jump,
                    default_transport.map(|t| t.to_db()),
                    default_forward_agent.map(i64::from),
                    id
                ],
            )?;
            Ok(())
        })?;

        self.get_group(id)
    }
    pub fn delete_group(&self, id: i64) -> Result<bool> {
        // Reserved groups (Favorites) can't be deleted.
        if let Some(g) = self.get_group(id)? {
            if g.reserved {
                return Ok(false);
            }
        }
        let deleted = self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let deleted = delete_group_on(conn, id)?;
            tx.commit()?;
            Ok(deleted)
        })?;
        Ok(deleted)
    }

    /// Id of the reserved Favorites group (auto-created by migrations).
    pub fn favorites_group_id(&self) -> Result<i64> {
        self.with_conn(favorites_group_id_on)
    }

    /// Replace all *non-reserved* group memberships for `host_id` with
    /// `group_ids`, and set the host's primary `group_id` to the first
    /// non-Favorites membership (or NULL). Reserved memberships (Favorites) are
    /// left intact so saving the host form never drops its favourite status.
    /// Then materialize the inherited identity (see [`materialize_identity`]).
    pub fn set_host_groups(&self, host_id: i64, group_ids: &[i64]) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            // Only clear non-reserved memberships; keep Favorites untouched.
            conn.execute(
                "DELETE FROM host_group_memberships
                 WHERE host_id = ?1
                   AND group_id IN (SELECT id FROM host_groups WHERE reserved = 0)",
                params![host_id],
            )?;
            for gid in group_ids {
                conn.execute(
                    "INSERT OR IGNORE INTO host_group_memberships (host_id, group_id)
                     VALUES (?1, ?2)",
                    params![host_id, gid],
                )?;
            }
            let primary = primary_group_id(conn, host_id)?;
            conn.execute(
                "UPDATE hosts SET group_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![primary, now_ts(), host_id],
            )?;
            materialize_identity(conn, host_id)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Add `host_id` to `group_id` (idempotent) and materialize the inherited
    pub fn add_host_to_group(&self, host_id: i64, group_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            add_host_to_group_on(conn, host_id, group_id)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Remove `host_id` from `group_id` (idempotent).
    pub fn remove_host_from_group(&self, host_id: i64, group_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM host_group_memberships WHERE host_id = ?1 AND group_id = ?2",
                params![host_id, group_id],
            )?;
            Ok(())
        })
    }

    // --- hosts ---

    pub fn create_host(&self, host: &NewHost) -> Result<ManagedHost> {
        self.with_conn(|conn| create_host_on(conn, host))
    }

    pub fn get_host(&self, id: i64) -> Result<Option<ManagedHost>> {
        self.with_conn(|conn| load_host_by_id(conn, id))
    }

    pub fn get_host_by_name(&self, name: &str) -> Result<Option<ManagedHost>> {
        self.with_conn(|conn| {
            let id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM hosts WHERE name = ?1",
                    params![name],
                    |row| row.get(0),
                )
                .optional()?;
            match id {
                Some(id) => load_host_by_id(conn, id),
                None => Ok(None),
            }
        })
    }

    pub fn list_hosts(&self) -> Result<Vec<ManagedHost>> {
        self.list_hosts_filtered(None)
    }

    pub fn list_hosts_filtered(&self, source: Option<HostSource>) -> Result<Vec<ManagedHost>> {
        self.with_conn(|conn| {
            let ids: Vec<i64> = match source {
                None => {
                    let mut stmt =
                        conn.prepare("SELECT id FROM hosts ORDER BY sort_order, name")?;
                    let rows = stmt.query_map([], |row| row.get(0))?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
                Some(src) => {
                    let mut stmt = conn.prepare(
                        "SELECT id FROM hosts WHERE source = ?1 ORDER BY sort_order, name",
                    )?;
                    let rows = stmt.query_map(params![src.as_str()], |row| row.get(0))?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
            };

            ids.into_iter()
                .map(|id| load_host_by_id(conn, id)?.context("host row missing after list query"))
                .collect()
        })
    }

    pub fn update_host(&self, id: i64, update: &HostUpdate) -> Result<Option<ManagedHost>> {
        if let Some(name) = &update.name {
            reject_option_like("name", name)?;
        }
        if let Some(address) = &update.address {
            reject_option_like("address", address)?;
        }
        if let Some(Some(user)) = &update.username {
            reject_option_like("username", user)?;
        }
        // Read-merge-write under one transaction on one connection: a
        // concurrent writer (watcher reimport, second instance) can no longer
        // slip between the read and the write and get its change overwritten.
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;

            let current = match load_host_by_id(conn, id)? {
                Some(v) => v,
                None => return Ok(None),
            };

            if current.source == HostSource::SshConfig && update_changes_connection_fields(update) {
                anyhow::bail!("connection fields are read-only for ssh_config hosts");
            }

            let label = match &update.label {
                Some(v) => v.clone(),
                None => current.label.clone(),
            };
            let name = update.name.as_ref().unwrap_or(&current.name).clone();
            let address = update.address.as_ref().unwrap_or(&current.address).clone();
            let port = match update.port {
                Some(v) => v,
                None => current.port,
            };
            let group_id = match &update.group_id {
                Some(v) => *v,
                None => current.group_id,
            };
            let identity_id = match &update.identity_id {
                Some(v) => *v,
                None => current.identity_id,
            };
            let tags = update.tags.as_ref().unwrap_or(&current.tags).clone();
            let notes = match &update.notes {
                Some(v) => v.clone(),
                None => current.notes.clone(),
            };
            let os_icon = match &update.os_icon {
                Some(v) => v.clone(),
                None => current.os_icon.clone(),
            };
            let proxy_jump = match &update.proxy_jump {
                Some(v) => v.clone(),
                None => current.proxy_jump.clone(),
            };
            let forward_agent = match update.forward_agent {
                Some(v) => v,
                None => current.forward_agent,
            };
            let remote_command = match &update.remote_command {
                Some(v) => v.clone(),
                None => current.remote_command.clone(),
            };
            let environment = match &update.environment {
                Some(v) => v.clone(),
                None => current.environment.clone(),
            };
            let favorite = update.favorite.unwrap_or(current.favorite);
            let sort_order = update.sort_order.unwrap_or(current.sort_order);
            let has_password = update.has_password.unwrap_or(current.has_password);
            let secret_lookup = match &update.secret_lookup {
                Some(v) => v.clone(),
                None => current.secret_lookup.clone(),
            };
            let username = match &update.username {
                Some(v) => v.clone(),
                None => current.username.clone(),
            };
            let session_logging = update
                .session_logging
                .unwrap_or(current.session_logging);
            let ping = update.ping.unwrap_or(current.ping);
            let transport = match update.transport {
                Some(v) => v,
                None => current.transport,
            };
            let tags_json = tags_to_json(&tags)?;
            let now = now_ts();

            conn.execute(
                "UPDATE hosts
                 SET name = ?1, label = ?2, address = ?3, port = ?4, group_id = ?5, identity_id = ?6,
                     os_icon = ?7, tags = ?8, notes = ?9, proxy_jump = ?10, forward_agent = ?11,
                     remote_command = ?12, favorite = ?13, sort_order = ?14, has_password = ?15, username = ?16, updated_at = ?17,
                     environment = ?19, session_logging = ?20, transport = ?21, ping = ?22,
                     secret_lookup = ?23
                 WHERE id = ?18",
                params![
                    name,
                    label,
                    address,
                    port.map(i64::from),
                    group_id,
                    identity_id,
                    os_icon,
                    tags_json,
                    notes,
                    proxy_jump,
                    forward_agent.map(i64::from),
                    remote_command,
                    i64::from(favorite),
                    sort_order,
                    i64::from(has_password),
                    username,
                    now,
                    id,
                    environment,
                    session_logging.to_db(),
                    transport.map(|t| t.to_db()),
                    ping.to_db(),
                    secret_lookup,
                ],
            )?;

            // Single-group edit path: when the primary group changes, move the
            // membership too (drop the old primary, add the new one). Other
            // memberships (Favorites, extra groups) are left untouched. The
            // multi-select save path uses `set_host_groups` directly instead.
            if update.group_id.is_some() && group_id != current.group_id {
                if let Some(old) = current.group_id {
                    conn.execute(
                        "DELETE FROM host_group_memberships WHERE host_id = ?1 AND group_id = ?2",
                        params![id, old],
                    )?;
                }
                if let Some(new) = group_id {
                    conn.execute(
                        "INSERT OR IGNORE INTO host_group_memberships (host_id, group_id)
                         VALUES (?1, ?2)",
                        params![id, new],
                    )?;
                }
            }

            // Favourite status is stored as Favorites membership (source of
            // truth for reads); sync it when the caller sets `favorite`.
            if let Some(fav) = update.favorite {
                sync_favorite_membership(conn, id, fav)?;
            }

            let updated = load_host_by_id(conn, id)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn set_host_last_connected(&self, id: i64, ts: i64) -> Result<()> {
        let now = now_ts();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE hosts SET last_connected = ?1, updated_at = ?2 WHERE id = ?3",
                params![ts, now, id],
            )?;
            Ok(())
        })
    }

    pub fn delete_host(&self, id: i64) -> Result<DeleteHostOutcome> {
        let Some(current) = self.get_host(id)? else {
            return Ok(DeleteHostOutcome::NotFound);
        };
        if current.source != HostSource::Launcher {
            return Ok(DeleteHostOutcome::NotLauncher);
        }

        let deleted = self.with_conn(|conn| delete_host_on(conn, id))?;
        if deleted {
            Ok(DeleteHostOutcome::Deleted)
        } else {
            Ok(DeleteHostOutcome::NotFound)
        }
    }

    /// Swap `sort_order` values between two launcher hosts.
    pub fn swap_host_sort_orders(&self, id_a: i64, id_b: i64) -> Result<()> {
        // Atomic: a crash between the two updates must not leave both hosts
        // with the same sort_order.
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let so_a: i64 = conn
                .query_row(
                    "SELECT sort_order FROM hosts WHERE id = ?1",
                    params![id_a],
                    |row| row.get(0),
                )
                .optional()?
                .context("host a missing for sort swap")?;
            let so_b: i64 = conn
                .query_row(
                    "SELECT sort_order FROM hosts WHERE id = ?1",
                    params![id_b],
                    |row| row.get(0),
                )
                .optional()?
                .context("host b missing for sort swap")?;
            let now = now_ts();
            conn.execute(
                "UPDATE hosts SET sort_order = ?1, updated_at = ?2 WHERE id = ?3",
                params![so_b, now, id_a],
            )?;
            conn.execute(
                "UPDATE hosts SET sort_order = ?1, updated_at = ?2 WHERE id = ?3",
                params![so_a, now, id_b],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Insert or update a host imported from ssh config. Never overwrites launcher rows.
    pub fn upsert_ssh_config_host(
        &self,
        import: &SshConfigHostImport,
    ) -> Result<UpsertSshConfigOutcome> {
        if let Some(existing) = self.get_host_by_name(&import.name)? {
            if existing.source == HostSource::Launcher {
                return Ok(UpsertSshConfigOutcome::SkippedLauncher);
            }

            let tags_json = tags_to_json(&existing.tags)?;
            let now = now_ts();
            self.with_conn(|conn| {
                conn.execute(
                    "UPDATE hosts
                     SET address = ?1, port = ?2, proxy_jump = ?3, forward_agent = ?4,
                         remote_command = ?5, ssh_config_hash = ?6, tags = ?7, notes = ?8,
                         favorite = ?9, last_connected = ?10, updated_at = ?11, transport = ?13
                     WHERE id = ?12",
                    params![
                        import.address,
                        i64::from(import.port),
                        import.proxy_jump,
                        i64::from(import.forward_agent),
                        import.remote_command,
                        import.ssh_config_hash,
                        tags_json,
                        existing.notes,
                        i64::from(existing.favorite),
                        existing.last_connected,
                        now,
                        existing.id,
                        // Like notes and favorite, the transport is SSHub's own
                        // override; `None` (inherit from the group) must stay
                        // `None`, not turn into an explicit ssh.
                        existing.transport.map(|t| t.to_db()),
                    ],
                )?;
                sync_favorite_membership(conn, existing.id, existing.favorite)?;
                Ok(())
            })?;
            return Ok(UpsertSshConfigOutcome::Updated);
        }

        let now = now_ts();
        let tags_json = tags_to_json(&import.tags)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO hosts
                    (name, label, address, port, tags, notes, environment, proxy_jump, forward_agent,
                     remote_command, favorite, last_connected, source, ssh_config_hash,
                     session_logging, transport, ping, created_at, updated_at)
                 VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?13, ?6, ?7, ?8, ?9, ?10, 'ssh_config', ?11, ?14, ?15, ?16, ?12, ?12)",
                params![
                    import.name,
                    import.address,
                    i64::from(import.port),
                    tags_json,
                    import.notes,
                    import.proxy_jump,
                    i64::from(import.forward_agent),
                    import.remote_command,
                    i64::from(import.favorite),
                    import.last_connected,
                    import.ssh_config_hash,
                    now,
                    import.environment,
                    import.session_logging.to_db(),
                    import.transport.to_db(),
                    import.ping.to_db(),
                ],
            )?;
            if import.favorite {
                let id = conn.last_insert_rowid();
                sync_favorite_membership(conn, id, true)?;
            }
            Ok(())
        })?;
        Ok(UpsertSshConfigOutcome::Inserted)
    }

    /// Return `base` if no managed host already uses that name, otherwise the
    /// first free `base-2`, `base-3`, … variant. `exclude_id` lets an edit keep
    /// its own current name. Used to avoid the `hosts.name` UNIQUE constraint
    /// firing (which would otherwise bubble up as a fatal error).
    pub fn unique_host_name(&self, base: &str, exclude_id: Option<i64>) -> Result<String> {
        let is_free = |name: &str| -> Result<bool> {
            match self.get_host_by_name(name)? {
                Some(existing) => Ok(Some(existing.id) == exclude_id),
                None => Ok(true),
            }
        };
        if is_free(base)? {
            return Ok(base.to_string());
        }
        let mut suffix = 2u32;
        loop {
            let candidate = format!("{base}-{suffix}");
            if is_free(&candidate)? {
                return Ok(candidate);
            }
            suffix += 1;
        }
    }

    pub fn duplicate_host(&self, id: i64) -> Result<Option<ManagedHost>> {
        let current = match self.get_host(id)? {
            Some(v) => v,
            None => return Ok(None),
        };

        let mut name = format!("{}-copy", current.name);
        let mut suffix = 2u32;
        while self.get_host_by_name(&name)?.is_some() {
            name = format!("{}-copy-{}", current.name, suffix);
            suffix += 1;
        }

        self.create_host(&NewHost {
            name,
            label: current.label.clone(),
            address: current.address.clone(),
            port: current.port,
            group_id: current.group_id,
            identity_id: current.identity_id,
            os_icon: current.os_icon.clone(),
            tags: current.tags.clone(),
            notes: current.notes.clone(),
            proxy_jump: current.proxy_jump.clone(),
            forward_agent: current.forward_agent,
            remote_command: current.remote_command.clone(),
            source: HostSource::Launcher,
            has_password: false,
            secret_lookup: current.secret_lookup.clone(),
            username: current.username.clone(),
            session_logging: current.session_logging,
            ping: current.ping,
            transport: current.transport,
        })
        .map(Some)
    }

    // --- auth events ---

    pub fn log_auth_event(
        &self,
        host_name: &str,
        username: Option<&str>,
        via: &str,
        status: &str,
        note: &str,
        log_path: Option<&str>,
    ) -> Result<()> {
        let now = now_ts();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO auth_events (host_name, username, via, status, note, log_path, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![host_name, username, via, status, note, log_path, now],
            )?;
            Ok(())
        })
    }

    /// Audit event count per host name (hosts without events are absent).
    pub fn auth_event_counts(&self) -> Result<std::collections::HashMap<String, usize>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT host_name, COUNT(*) FROM auth_events GROUP BY host_name")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
    }

    /// Every audit event of one host, oldest first (insertion order).
    pub fn list_auth_events_for_host(&self, host_name: &str) -> Result<Vec<AuthEvent>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, host_name, username, via, status, note, log_path, created_at
                 FROM auth_events WHERE host_name = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![host_name], |row| {
                Ok(AuthEvent {
                    id: row.get(0)?,
                    host_name: row.get(1)?,
                    username: row.get(2)?,
                    via: row.get(3)?,
                    status: row.get(4)?,
                    note: row.get(5)?,
                    log_path: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    pub fn list_auth_events(&self, limit: usize) -> Result<Vec<AuthEvent>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, host_name, username, via, status, note, log_path, created_at
                 FROM auth_events ORDER BY created_at DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |row| {
                Ok(AuthEvent {
                    id: row.get(0)?,
                    host_name: row.get(1)?,
                    username: row.get(2)?,
                    via: row.get(3)?,
                    status: row.get(4)?,
                    note: row.get(5)?,
                    log_path: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    pub fn list_auth_events_filtered(
        &self,
        status_filter: Option<&str>,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<AuthEvent>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, host_name, username, via, status, note, log_path, created_at FROM auth_events",
            );
            let mut conditions = Vec::new();
            if status_filter.is_some() {
                conditions.push("status = ?1");
            }
            if since.is_some() {
                conditions.push(if status_filter.is_some() {
                    "created_at >= ?2"
                } else {
                    "created_at >= ?1"
                });
            }
            if !conditions.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&conditions.join(" AND "));
            }
            sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
            // param index for limit
            let limit_idx = 1 + status_filter.is_some() as u8 + since.is_some() as u8;
            sql.push_str(&limit_idx.to_string());

            let mut stmt = conn.prepare(&sql)?;

            let mut param_idx = 1;
            let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            if let Some(s) = status_filter {
                params_vec.push(Box::new(s.to_string()));
                param_idx += 1;
            }
            if let Some(ts) = since {
                params_vec.push(Box::new(ts));
                param_idx += 1;
            }
            let _ = param_idx;
            params_vec.push(Box::new(limit as i64));

            let params_refs: Vec<&dyn rusqlite::types::ToSql> =
                params_vec.iter().map(|p| p.as_ref()).collect();

            let rows = stmt.query_map(params_refs.as_slice(), |row| {
                Ok(AuthEvent {
                    id: row.get(0)?,
                    host_name: row.get(1)?,
                    username: row.get(2)?,
                    via: row.get(3)?,
                    status: row.get(4)?,
                    note: row.get(5)?,
                    log_path: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    /// Count events by status for the last N days.
    pub fn auth_event_stats(&self, days: i64) -> Result<(i64, i64)> {
        let (ok, fail, _) = self.auth_event_stats_filtered(days, None, false)?;
        Ok((ok, fail))
    }

    /// CLI stats with optional via filter and retry bucket.
    pub fn auth_event_stats_filtered(
        &self,
        days: i64,
        via: Option<&str>,
        include_retry: bool,
    ) -> Result<(i64, i64, i64)> {
        let cutoff = now_ts() - days * 86400;
        self.with_conn(|conn| {
            let via_clause = via_filter_sql(via);
            let ok: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM auth_events
                     WHERE status IN ('ok', 'launched') AND created_at >= ?1{via_clause}"
                ),
                params![cutoff],
                |row| row.get(0),
            )?;
            let fail: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM auth_events
                     WHERE status NOT IN ('ok', 'launched', 'retry') AND created_at >= ?1{via_clause}"
                ),
                params![cutoff],
                |row| row.get(0),
            )?;
            let retry = if include_retry {
                conn.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM auth_events
                         WHERE status = 'retry' AND created_at >= ?1{via_clause}"
                    ),
                    params![cutoff],
                    |row| row.get(0),
                )?
            } else {
                0
            };
            Ok((ok, fail, retry))
        })
    }

    /// Extended audit list for CLI (`--via`, `--host`, status buckets).
    pub fn list_auth_events_cli(
        &self,
        status: Option<&str>,
        since: Option<i64>,
        via: Option<&str>,
        host_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuthEvent>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, host_name, username, via, status, note, log_path, created_at FROM auth_events",
            );
            let mut conds: Vec<String> = Vec::new();
            if let Some(s) = status.filter(|s| *s != "all") {
                conds.push(status_sql(s));
            }
            if since.is_some() {
                conds.push("created_at >= ?".into());
            }
            if let Some(v) = via.filter(|v| *v != "all") {
                conds.push(via_condition(v));
            }
            if host_name.is_some() {
                conds.push("host_name = ?".into());
            }
            if !conds.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&conds.join(" AND "));
            }
            sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");

            let mut bind: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            if let Some(ts) = since {
                bind.push(Box::new(ts));
            }
            if let Some(h) = host_name {
                bind.push(Box::new(h.to_string()));
            }
            bind.push(Box::new(limit as i64));

            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::types::ToSql> = bind.iter().map(|b| b.as_ref()).collect();
            let rows = stmt.query_map(refs.as_slice(), |row| {
                Ok(AuthEvent {
                    id: row.get(0)?,
                    host_name: row.get(1)?,
                    username: row.get(2)?,
                    via: row.get(3)?,
                    status: row.get(4)?,
                    note: row.get(5)?,
                    log_path: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }
}
/// Connection-level group insert for multi-statement transfers: the caller
/// holds the transaction (see `store::transfer::apply_transfer_plan`).
pub(super) fn create_group_on(
    conn: &rusqlite::Connection,
    group: &NewHostGroup,
) -> Result<HostGroup> {
    let now = now_ts();
    conn.execute(
        "INSERT INTO host_groups
            (name, sort_order, default_identity_id, default_username, default_port,
             default_proxy_jump, default_transport, default_forward_agent,
             parent_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            group.name,
            group.sort_order,
            group.default_identity_id,
            group.default_username,
            group.default_port.map(i64::from),
            group.default_proxy_jump,
            group.default_transport.map(|t| t.to_db()),
            group.default_forward_agent.map(i64::from),
            group.parent_id,
            now
        ],
    )?;
    Ok(HostGroup {
        id: conn.last_insert_rowid(),
        name: group.name.clone(),
        sort_order: group.sort_order,
        default_identity_id: group.default_identity_id,
        default_username: group.default_username.clone(),
        default_port: group.default_port,
        default_proxy_jump: group.default_proxy_jump.clone(),
        default_transport: group.default_transport,
        default_forward_agent: group.default_forward_agent,
        parent_id: group.parent_id,
        reserved: false,
    })
}

/// Connection-level audit event insert under `host_name`, keeping the original
/// timestamp (caller holds the transaction). Used by profile transfers.
pub(super) fn insert_auth_event_on(
    conn: &rusqlite::Connection,
    host_name: &str,
    event: &AuthEvent,
) -> Result<()> {
    conn.execute(
        "INSERT INTO auth_events (host_name, username, via, status, note, log_path, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            host_name,
            event.username,
            event.via,
            event.status,
            event.note,
            event.log_path,
            event.created_at
        ],
    )?;
    Ok(())
}

/// Connection-level delete of audit events by id (caller holds the
/// transaction). The move phase of a profile transfer passes the ids it
/// copied, so events written meanwhile stay.
pub(super) fn delete_auth_events_on(conn: &rusqlite::Connection, ids: &[i64]) -> Result<()> {
    for id in ids {
        conn.execute("DELETE FROM auth_events WHERE id = ?1", params![id])?;
    }
    Ok(())
}

/// [`LauncherStore::get_host`] on a caller-held connection.
pub(super) fn get_host_on(conn: &rusqlite::Connection, id: i64) -> Result<Option<ManagedHost>> {
    load_host_by_id(conn, id)
}

/// Delete one host's audit events with an id above `floor`, returning how many
/// went: only what a transfer inserted, never older rows under the same name.
pub(super) fn delete_auth_events_since_on(
    conn: &rusqlite::Connection,
    host_name: &str,
    floor: i64,
) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM auth_events WHERE host_name = ?1 AND id > ?2",
        params![host_name, floor],
    )?)
}

/// The checks [`create_host_on`] makes before it inserts, for an import
/// preview that must refuse exactly what the import would.
pub(crate) fn check_new_host(host: &NewHost) -> Result<()> {
    reject_option_like("name", &host.name)?;
    reject_option_like("address", &host.address)?;
    if let Some(user) = &host.username {
        reject_option_like("username", user)?;
    }
    Ok(())
}

/// Connection-level host insert + reload (caller holds the transaction).
pub(super) fn create_host_on(conn: &rusqlite::Connection, host: &NewHost) -> Result<ManagedHost> {
    check_new_host(host)?;
    let now = now_ts();
    let tags_json = tags_to_json(&host.tags)?;
    let source = host.source.as_str();
    conn.execute(
        // sort_order gets the next value after the current max so each
        // new host is distinct; without this every host defaulted to 0
        // and manual-mode reordering (which swaps sort_order values) was
        // a permanent no-op.
        "INSERT INTO hosts
            (name, label, address, port, group_id, identity_id, os_icon, tags, notes,
             proxy_jump, forward_agent, remote_command, source, has_password, username,
             session_logging, transport, ping, secret_lookup, sort_order, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
             ?16, ?17, ?19, ?20,
             (SELECT COALESCE(MAX(sort_order), 0) + 1 FROM hosts), ?18, ?18)",
        params![
            host.name,
            host.label,
            host.address,
            host.port.map(i64::from),
            host.group_id,
            host.identity_id,
            host.os_icon,
            tags_json,
            host.notes,
            host.proxy_jump,
            host.forward_agent.map(i64::from),
            host.remote_command,
            source,
            i64::from(host.has_password),
            host.username,
            host.session_logging.to_db(),
            host.transport.map(|t| t.to_db()),
            now,
            host.ping.to_db(),
            host.secret_lookup,
        ],
    )?;
    let id = conn.last_insert_rowid();
    // Keep the join table consistent for single-group creation.
    if let Some(gid) = host.group_id {
        conn.execute(
            "INSERT OR IGNORE INTO host_group_memberships (host_id, group_id)
             VALUES (?1, ?2)",
            params![id, gid],
        )?;
    }
    load_host_by_id(conn, id)?.context("inserted host missing")
}

/// Connection-level group join + identity materialization (caller holds the
/// transaction).
pub(super) fn add_host_to_group_on(
    conn: &rusqlite::Connection,
    host_id: i64,
    group_id: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO host_group_memberships (host_id, group_id)
         VALUES (?1, ?2)",
        params![host_id, group_id],
    )?;
    materialize_identity(conn, host_id)?;
    Ok(())
}

/// Connection-level Favorites id (caller holds the transaction).
pub(super) fn favorites_group_id_on(conn: &rusqlite::Connection) -> Result<i64> {
    conn.query_row(
        "SELECT id FROM host_groups WHERE reserved = 1 ORDER BY id LIMIT 1",
        [],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Connection-level environment restore (caller holds the transaction).
/// `NewHost` carries no environment field, so transfers set it after insert.
pub(super) fn set_host_environment_on(
    conn: &rusqlite::Connection,
    host_id: i64,
    environment: &Option<String>,
) -> Result<()> {
    conn.execute(
        "UPDATE hosts SET environment = ?1 WHERE id = ?2",
        params![environment, host_id],
    )?;
    Ok(())
}

/// Connection-level host delete (caller holds the transaction).
pub(super) fn delete_host_on(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
    conn.execute("DELETE FROM hosts WHERE id = ?1", params![id])?;
    Ok(conn.changes() > 0)
}

/// Connection-level group delete with member promotion (caller holds the
/// transaction — never nests its own, unlike [`LauncherStore::delete_group`]).
/// The FK nulls hosts.group_id for hosts whose primary was this group, and
/// CASCADE drops its membership rows; the primary is then recomputed from a
/// remaining real membership so group_id doesn't desync.
pub(super) fn delete_group_on(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
    conn.execute("DELETE FROM host_groups WHERE id = ?1", params![id])?;
    let changed = conn.changes() > 0;
    conn.execute(
        "UPDATE hosts SET group_id = (
             SELECT m.group_id FROM host_group_memberships m
               JOIN host_groups g ON g.id = m.group_id
              WHERE m.host_id = hosts.id AND g.reserved = 0
              ORDER BY m.group_id LIMIT 1)
           WHERE group_id IS NULL",
        [],
    )?;
    Ok(changed)
}

/// Whether any group still names `identity_id` as its default (caller holds
/// the transaction). Used before deleting a transferred identity.
pub(super) fn group_default_uses_identity_on(
    conn: &rusqlite::Connection,
    identity_id: i64,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM host_groups WHERE default_identity_id = ?1",
        params![identity_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn status_sql(status: &str) -> String {
    match status {
        "ok" => "status IN ('ok', 'launched')".into(),
        "fail" => "status NOT IN ('ok', 'launched', 'retry')".into(),
        "retry" => "status = 'retry'".into(),
        other => format!("status = '{other}'"),
    }
}

/// True when a value would be read by ssh as an option rather than a host.
/// Exposed so the host form can say so while the form is still open, instead of
/// surfacing a store error through a TUI key handler.
pub fn is_option_like(value: &str) -> bool {
    value.starts_with('-')
}

/// Refuse a host field that ssh would read as an *option* instead of a value.
///
/// `name`, `address` and `username` all end up in the connection target
/// (`user@host`, or the bare alias for an ssh_config host), and a value starting
/// with `-` is parsed by ssh as a flag: an address of `-oProxyCommand=id` runs
/// `id` locally. `ssh::safe_ssh_target` neutralises such a row at connect time,
/// but nothing legitimate looks like this, and refusing the write is where the
/// user (or an import of a file someone else wrote) finds out. See issue #101.
fn reject_option_like(field: &str, value: &str) -> Result<()> {
    if is_option_like(value) {
        anyhow::bail!(
            "host {field} '{value}' starts with '-', which ssh reads as an option rather than \
             a host — refusing to store it"
        );
    }
    Ok(())
}

fn via_filter_sql(via: Option<&str>) -> String {
    match via {
        None | Some("all") => String::new(),
        Some(v) => format!(" AND {}", via_condition(v)),
    }
}

/// SQL condition for one `--via` bucket. `connect` is every interactive
/// connect, which logs its jump host (or `direct`) as `via`, so it is
/// everything the other buckets do not claim.
fn via_condition(via: &str) -> String {
    match via {
        "connect" => "via NOT IN ('tunnel', 'agent', 'exec', 'broadcast')".into(),
        other => format!("via = '{other}'"),
    }
}

fn load_host_by_id(conn: &rusqlite::Connection, id: i64) -> Result<Option<ManagedHost>> {
    conn.prepare(
        "SELECT h.id, h.name, h.label, h.address, h.port, h.group_id, h.identity_id,
                h.os_icon, h.tags, h.notes, h.proxy_jump, h.forward_agent, h.remote_command,
                h.sort_order, h.favorite, h.last_connected, h.source, h.ssh_config_hash,
                h.has_password, h.created_at, h.updated_at, h.username,
                g.id, g.name, g.sort_order, g.default_identity_id, g.default_username,
                g.default_port, g.default_proxy_jump, g.default_transport,
                g.default_forward_agent, g.parent_id, g.reserved,
                i.id, i.name, i.username, i.private_key, i.certificate, i.has_password,
                h.environment, h.session_logging, h.transport, h.ping, h.secret_lookup
         FROM hosts h
         LEFT JOIN host_groups g ON g.id = h.group_id
         LEFT JOIN identities i ON i.id = h.identity_id
         WHERE h.id = ?1",
    )?
    .query_row(params![id], row_to_managed_host)
    .optional()
    .map_err(anyhow::Error::from)
    .and_then(|opt| match opt {
        Some(mut host) => {
            host.groups = load_host_groups(conn, id)?;
            host.favorite = host.groups.iter().any(|g| g.reserved);
            Ok(Some(host))
        }
        None => Ok(None),
    })
}

/// Load every group a host belongs to (via the join table), in tree/sort order.
fn load_host_groups(conn: &rusqlite::Connection, host_id: i64) -> Result<Vec<HostGroup>> {
    let mut stmt = conn.prepare(
        "SELECT g.id, g.name, g.sort_order, g.default_identity_id, g.default_username,
                g.default_port, g.default_proxy_jump, g.default_transport,
                g.default_forward_agent, g.parent_id, g.reserved
         FROM host_group_memberships m
         JOIN host_groups g ON g.id = m.group_id
         WHERE m.host_id = ?1
         ORDER BY g.sort_order, g.name",
    )?;
    let rows = stmt.query_map(params![host_id], row_to_group)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// Id of the reserved Favorites group, looked up on an existing connection
/// (safe to call inside a `with_conn` closure without re-locking).
fn favorites_group_id_conn(conn: &rusqlite::Connection) -> Result<i64> {
    conn.query_row(
        "SELECT id FROM host_groups WHERE reserved = 1 AND name = ?1",
        params![super::migrate::FAVORITES_GROUP_NAME],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Add/remove a host's Favorites membership to match `favorite`.
fn sync_favorite_membership(
    conn: &rusqlite::Connection,
    host_id: i64,
    favorite: bool,
) -> Result<()> {
    let fav_id = favorites_group_id_conn(conn)?;
    if favorite {
        conn.execute(
            "INSERT OR IGNORE INTO host_group_memberships (host_id, group_id) VALUES (?1, ?2)",
            params![host_id, fav_id],
        )?;
    } else {
        conn.execute(
            "DELETE FROM host_group_memberships WHERE host_id = ?1 AND group_id = ?2",
            params![host_id, fav_id],
        )?;
    }
    Ok(())
}

/// First non-reserved (non-Favorites) group id among a host's memberships, in
/// (sort_order, name) order. `None` if it has no real group.
fn primary_group_id(conn: &rusqlite::Connection, host_id: i64) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT g.id FROM host_group_memberships m
         JOIN host_groups g ON g.id = m.group_id
         WHERE m.host_id = ?1 AND g.reserved = 0
         ORDER BY g.sort_order, g.name
         LIMIT 1",
        params![host_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Tree-depth of one group at conn level (roots are depth 0), memoized in
/// `depths`. Cycle-guarded; a truncated walk only under-reports a tie-break.
fn group_depth_conn(
    conn: &rusqlite::Connection,
    depths: &mut std::collections::HashMap<i64, usize>,
    group_id: i64,
) -> Result<usize> {
    if let Some(&d) = depths.get(&group_id) {
        return Ok(d);
    }
    let mut seen = std::collections::HashSet::new();
    let mut next = Some(group_id);
    let mut len: usize = 0;
    while let Some(id) = next {
        if !seen.insert(id) {
            break;
        }
        let row: Option<Option<i64>> = conn
            .query_row(
                "SELECT parent_id FROM host_groups WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        // None = missing group, ends the walk; Some(parent) counts this
        // group and continues (a NULL parent is a counted root).
        match row {
            None => break,
            Some(parent) => {
                len += 1;
                next = parent;
            }
        }
    }
    let depth = len.saturating_sub(1);
    depths.insert(group_id, depth);
    Ok(depth)
}

/// Most-specific default identity over every non-reserved membership chain of
/// `host_id`, evaluated at conn level: callers run inside `with_conn` (a
/// non-reentrant `std::sync::Mutex`), so this must NOT call `&self` store
/// methods (`get_group`, `group_ancestor_chain`, …) — those relock and
/// deadlock. Direct SQL only.
///
/// Ordering mirrors [`LauncherStore::ordered_default_groups`]: smallest chain
/// distance first, then deeper group, then the primary group's chain, then
/// smaller group id. `None` when no group on any chain sets an identity.
fn most_specific_identity(conn: &rusqlite::Connection, host_id: i64) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    // The primary is whatever `hosts.group_id` carries: `set_host_groups`
    // refreshes it just before materializing, and it is exactly what a later
    // `get_host` + `resolve_connection` treats as primary, so the stored
    // winner and the dynamic walk agree by construction.
    let primary: Option<i64> = conn
        .query_row(
            "SELECT group_id FROM hosts WHERE id = ?1",
            params![host_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let mut member_ids: Vec<i64> = conn
        .prepare(
            "SELECT m.group_id FROM host_group_memberships m
             JOIN host_groups g ON g.id = m.group_id
             WHERE m.host_id = ?1 AND g.reserved = 0
             ORDER BY m.group_id",
        )?
        .query_map(params![host_id], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // Primary-first, remaining memberships in id order: the member order the
    // resolver uses.
    member_ids.sort_unstable();
    member_ids.dedup();
    if let Some(p) = primary {
        if let Some(pos) = member_ids.iter().position(|&id| id == p) {
            member_ids.remove(pos);
            member_ids.insert(0, p);
        }
    }

    // (chain distance, group depth, primary chain, group id, identity id).
    let mut candidates: Vec<(usize, usize, bool, i64, i64)> = Vec::new();
    let mut depths: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for member in member_ids {
        let primary_chain = Some(member) == primary;
        let mut seen = std::collections::HashSet::new();
        let mut next = Some(member);
        let mut distance: usize = 0;
        while let Some(id) = next {
            if !seen.insert(id) {
                break;
            }
            let row: Option<(Option<i64>, Option<i64>, bool)> = conn
                .query_row(
                    "SELECT parent_id, default_identity_id, reserved
                     FROM host_groups WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((parent_id, default_identity, reserved)) = row else {
                break;
            };
            next = parent_id;
            if !reserved {
                if let Some(did) = default_identity {
                    let depth = group_depth_conn(conn, &mut depths, id)?;
                    candidates.push((distance, depth, primary_chain, id, did));
                }
            }
            distance += 1;
        }
    }
    Ok(candidates
        .into_iter()
        .min_by(|a, b| {
            a.0.cmp(&b.0) // chain distance: nearer wins
                .then(b.1.cmp(&a.1)) // tree-depth: deeper wins
                .then(b.2.cmp(&a.2)) // primary group's chain wins
                .then(a.3.cmp(&b.3)) // determinism
        })
        .map(|(_, _, _, _, did)| did))
}

/// Concretise an inherited group identity so it stays stable across membership
/// changes: if the host now belongs to >1 group and its own `identity_id` is
/// NULL, store the most-specific winner over every member chain (nearest chain
/// distance, then deeper group, then the primary chain, then smaller group id
/// — the same order `resolve_connection` resolves with). When no chain sets an
/// identity the host keeps NULL and inherits dynamically. Explicit host
/// identities are never overwritten. Single-membership hosts are untouched
/// (their winner is just the primary chain's nearest setter, which resolution
/// already finds dynamically).
fn materialize_identity(conn: &rusqlite::Connection, host_id: i64) -> Result<()> {
    // Count only REAL (non-reserved) groups: joining the Favorites group by
    // favouriting a host must not trigger identity materialization.
    let membership_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM host_group_memberships m
           JOIN host_groups g ON g.id = m.group_id
          WHERE m.host_id = ?1 AND g.reserved = 0",
        params![host_id],
        |row| row.get(0),
    )?;
    if membership_count <= 1 {
        return Ok(());
    }
    let identity_id: Option<i64> = conn.query_row(
        "SELECT identity_id FROM hosts WHERE id = ?1",
        params![host_id],
        |row| row.get(0),
    )?;
    if identity_id.is_some() {
        return Ok(());
    }
    if let Some(did) = most_specific_identity(conn, host_id)? {
        conn.execute(
            "UPDATE hosts SET identity_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![did, now_ts(), host_id],
        )?;
    }
    Ok(())
}

/// Reorder a flat, sort-ordered group list into depth-first tree order: every
/// parent is immediately followed by its subtree. A `seen` guard both prevents
/// a malformed parent cycle from looping and rescues any orphan (parent id that
/// doesn't resolve) by appending it at the end.
fn tree_ordered_groups(flat: Vec<HostGroup>) -> Vec<HostGroup> {
    fn push_children(
        parent: Option<i64>,
        flat: &[HostGroup],
        seen: &mut std::collections::HashSet<i64>,
        out: &mut Vec<HostGroup>,
    ) {
        for g in flat.iter().filter(|g| g.parent_id == parent) {
            if !seen.insert(g.id) {
                continue;
            }
            out.push(g.clone());
            push_children(Some(g.id), flat, seen, out);
        }
    }

    let mut out = Vec::with_capacity(flat.len());
    let mut seen = std::collections::HashSet::new();
    push_children(None, &flat, &mut seen, &mut out);
    // Any group not reached from a root (orphaned/cyclic parent) still shows up.
    for g in &flat {
        if seen.insert(g.id) {
            out.push(g.clone());
        }
    }
    out
}

/// Connection-level [`LauncherStore::get_group`] (caller holds the transaction).
pub(super) fn get_group_on(conn: &rusqlite::Connection, id: i64) -> Result<Option<HostGroup>> {
    conn.prepare(
        "SELECT id, name, sort_order, default_identity_id, default_username,
                default_port, default_proxy_jump, default_transport,
                default_forward_agent, parent_id, reserved
         FROM host_groups WHERE id = ?1",
    )?
    .query_row(params![id], row_to_group)
    .optional()
    .map_err(Into::into)
}

fn row_to_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostGroup> {
    Ok(HostGroup {
        id: row.get(0)?,
        name: row.get(1)?,
        sort_order: row.get(2)?,
        default_identity_id: row.get(3)?,
        default_username: row.get(4)?,
        default_port: row
            .get::<_, Option<i64>>(5)?
            .and_then(|v| u16::try_from(v).ok()),
        default_proxy_jump: row.get(6)?,
        default_transport: row
            .get::<_, Option<String>>(7)?
            .map(|s| SessionTransport::from_db(Some(s.as_str()))),
        default_forward_agent: row.get::<_, Option<i64>>(8)?.map(|v| v != 0),
        parent_id: row.get(9)?,
        reserved: row.get::<_, i64>(10)? != 0,
    })
}

fn row_to_managed_host(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedHost> {
    let tags_raw: String = row.get(8)?;
    let tags = tags_from_json(Some(tags_raw)).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;

    let source_raw: String = row.get(16)?;
    let source = HostSource::parse(&source_raw).unwrap_or(HostSource::Launcher);

    let group = match row.get::<_, Option<i64>>(22)? {
        Some(_) => Some(HostGroup {
            id: row.get(22)?,
            name: row.get(23)?,
            sort_order: row.get(24)?,
            default_identity_id: row.get(25)?,
            default_username: row.get(26)?,
            default_port: row
                .get::<_, Option<i64>>(27)?
                .and_then(|v| u16::try_from(v).ok()),
            default_proxy_jump: row.get(28)?,
            default_transport: row
                .get::<_, Option<String>>(29)?
                .map(|s| SessionTransport::from_db(Some(s.as_str()))),
            default_forward_agent: row.get::<_, Option<i64>>(30)?.map(|v| v != 0),
            parent_id: row.get(31)?,
            reserved: row.get::<_, i64>(32).unwrap_or(0) != 0,
        }),
        None => None,
    };

    let identity = match row.get::<_, Option<i64>>(33)? {
        Some(_) => Some(super::types::Identity {
            id: row.get(33)?,
            name: row.get(34)?,
            username: row.get(35)?,
            private_key: str_to_path(row.get(36)?),
            certificate: str_to_path(row.get(37)?),
            has_password: row.get::<_, i64>(38).unwrap_or(0) != 0,
        }),
        None => None,
    };

    Ok(ManagedHost {
        id: row.get(0)?,
        name: row.get(1)?,
        label: row.get(2)?,
        address: row.get(3)?,
        port: row
            .get::<_, Option<i64>>(4)?
            .and_then(|v| u16::try_from(v).ok()),
        group_id: row.get(5)?,
        identity_id: row.get(6)?,
        group,
        groups: Vec::new(),
        identity,
        os_icon: row.get(7)?,
        tags,
        notes: row.get(9)?,
        proxy_jump: row.get(10)?,
        forward_agent: row.get::<_, Option<i64>>(11)?.map(|v| v != 0),
        remote_command: row.get(12)?,
        environment: row.get(39)?,
        sort_order: row.get(13)?,
        favorite: row.get::<_, i64>(14)? != 0,
        last_connected: row.get(15)?,
        source,
        ssh_config_hash: row.get(17)?,
        has_password: row.get::<_, i64>(18).unwrap_or(0) != 0,
        secret_lookup: row.get(43)?,
        username: row.get(21)?,
        session_logging: SessionLoggingOverride::from_db(row.get(40).ok()),
        transport: row
            .get::<_, Option<String>>(41)?
            .map(|s| SessionTransport::from_db(Some(s.as_str()))),
        ping: SessionLoggingOverride::from_db(row.get(42).ok()),
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn tags_to_json(tags: &[String]) -> Result<String> {
    Ok(serde_json::to_string(tags)?)
}

fn tags_from_json(raw: Option<String>) -> Result<Vec<String>> {
    match raw {
        None => Ok(Vec::new()),
        Some(s) if s.is_empty() => Ok(Vec::new()),
        Some(s) => Ok(serde_json::from_str(&s)?),
    }
}

fn str_to_path(raw: Option<String>) -> Option<std::path::PathBuf> {
    raw.filter(|s| !s.is_empty()).map(std::path::PathBuf::from)
}

fn update_changes_connection_fields(update: &HostUpdate) -> bool {
    update.name.is_some()
        || update.address.is_some()
        || update.port.is_some()
        || update.proxy_jump.is_some()
        || update.forward_agent.is_some()
        || update.remote_command.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrate::FAVORITES_GROUP_NAME;
    use crate::store::{HostSource, LauncherStore, NewHost, NewHostGroup};

    #[test]
    fn list_groups_returns_tree_order() {
        let store = LauncherStore::open_in_memory().unwrap();
        // Insert so that flat (sort_order) order interleaves a child between
        // unrelated roots — the bug the tree ordering fixes.
        let acme_core = store
            .create_group(&NewHostGroup {
                name: "acme-core".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();
        let acme = store
            .create_group(&NewHostGroup {
                name: "acme".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        let acme_dev = store
            .create_group(&NewHostGroup {
                name: "acme-dev".into(),
                sort_order: 2,
                parent_id: Some(acme.id),
                ..Default::default()
            })
            .unwrap();

        let names: Vec<String> = store
            .list_groups()
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect();
        // A child must immediately follow its parent, not sit under an
        // unrelated root that merely precedes it in sort order.
        let pos = |n: &str| names.iter().position(|x| x == n).unwrap();
        assert!(
            pos("acme") + 1 == pos("acme-dev"),
            "child follows its parent: {names:?}"
        );
        assert!(pos("acme-core") < pos("acme"), "roots keep sort order");
        let _ = (acme_core, acme_dev);
    }

    #[test]
    fn auth_stats_count_launched_as_success() {
        let store = LauncherStore::open_in_memory().unwrap();
        store
            .log_auth_event(
                "h1",
                Some("root"),
                "direct",
                "launched",
                "session started",
                None,
            )
            .unwrap();
        store
            .log_auth_event(
                "h2",
                Some("root"),
                "direct",
                "launched",
                "session started",
                None,
            )
            .unwrap();
        store
            .log_auth_event("h3", None, "direct", "fail", "spawn failed", None)
            .unwrap();

        let (ok, fail) = store.auth_event_stats(7).unwrap();
        assert_eq!(ok, 2, "launched connects must count as ok");
        assert_eq!(fail, 1);
    }

    /// Broadcast runs are audited under `via = 'broadcast'`: they have their own
    /// `--via` bucket and are not interactive connects.
    #[test]
    fn broadcast_rows_have_their_own_via_bucket() {
        let store = LauncherStore::open_in_memory().unwrap();
        for (host, via) in [("a", "direct"), ("b", "broadcast"), ("c", "exec")] {
            store
                .log_auth_event(host, None, via, "launched", "", None)
                .unwrap();
        }
        let hosts = |via: &str| -> Vec<String> {
            store
                .list_auth_events_cli(None, None, Some(via), None, 10)
                .unwrap()
                .into_iter()
                .map(|e| e.host_name)
                .collect()
        };
        assert_eq!(hosts("broadcast"), ["b"]);
        assert_eq!(hosts("connect"), ["a"]);

        let stats = |via: &str| {
            store
                .auth_event_stats_filtered(7, Some(via), false)
                .unwrap()
        };
        assert_eq!(stats("broadcast"), (1, 0, 0));
        assert_eq!(stats("connect"), (1, 0, 0));
    }

    #[test]
    fn auth_event_log_path_roundtrip() {
        let store = LauncherStore::open_in_memory().unwrap();
        let path = "/tmp/sshub/logs/web/";
        store
            .log_auth_event(
                "web",
                Some("root"),
                "direct",
                "launched",
                "session started",
                Some(path),
            )
            .unwrap();
        let events = store.list_auth_events(1).unwrap();
        assert_eq!(events[0].log_path.as_deref(), Some(path));
    }

    #[test]
    fn auth_event_log_dir_note_format() {
        let store = LauncherStore::open_in_memory().unwrap();
        let dir = "/home/user/.local/share/sshub/logs/web_prod-42";
        store
            .log_auth_event(
                "web/prod",
                Some("deploy"),
                "direct",
                "launched",
                "session started",
                Some(dir),
            )
            .unwrap();
        let events = store.list_auth_events(1).unwrap();
        assert_eq!(events[0].log_path.as_deref(), Some(dir));
    }

    #[cfg(unix)]
    #[test]
    fn open_restricts_db_and_dir_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data");
        let db = dir.join("launcher.db");
        let _store = LauncherStore::open(&db).unwrap();

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let db_mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "data dir must be owner-only");
        assert_eq!(db_mode, 0o600, "launcher.db must be owner-only");
    }

    #[test]
    fn group_crud_roundtrip() {
        let store = LauncherStore::open_in_memory().unwrap();

        let a = store
            .create_group(&NewHostGroup {
                name: "prod".into(),
                sort_order: 10,
                ..Default::default()
            })
            .unwrap();
        let b = store
            .create_group(&NewHostGroup {
                name: "dev".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();

        // The reserved Favorites group always exists and sorts first; assert on
        // the user-created groups only.
        let listed: Vec<HostGroup> = store
            .list_groups()
            .unwrap()
            .into_iter()
            .filter(|g| !g.reserved)
            .collect();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, b.id);
        assert_eq!(listed[0].name, "dev");
        assert_eq!(listed[1].id, a.id);

        let updated = store
            .update_group(
                a.id,
                &HostGroupUpdate {
                    name: Some("production".into()),
                    sort_order: Some(5),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "production");
        assert_eq!(updated.sort_order, 5);

        assert!(store.delete_group(b.id).unwrap());
        assert!(store.get_group(b.id).unwrap().is_none());
        assert_eq!(
            store
                .list_groups()
                .unwrap()
                .into_iter()
                .filter(|g| !g.reserved)
                .count(),
            1
        );
    }

    #[test]
    fn secret_lookup_round_trips_through_create_update_duplicate() {
        let store = LauncherStore::open_in_memory().unwrap();
        let mut nh = NewHost::launcher("web", "10.0.0.1");
        nh.secret_lookup = Some("URL=ssh://root@web:22".into());
        let id = store.create_host(&nh).unwrap().id;
        let get = |id| store.get_host(id).unwrap().unwrap().secret_lookup;
        assert_eq!(get(id).as_deref(), Some("URL=ssh://root@web:22"));

        let copy = store.duplicate_host(id).unwrap().unwrap();
        assert_eq!(get(copy.id).as_deref(), Some("URL=ssh://root@web:22"));

        let mut update = HostUpdate {
            secret_lookup: Some(Some("Uuid=abc".into())),
            ..Default::default()
        };
        store.update_host(id, &update).unwrap();
        assert_eq!(get(id).as_deref(), Some("Uuid=abc"));
        update.secret_lookup = Some(None);
        store.update_host(id, &update).unwrap();
        assert_eq!(get(id), None);
    }

    #[test]
    fn group_default_identity_round_trips() {
        let store = LauncherStore::open_in_memory().unwrap();
        let identity_id = store.list_identities().unwrap()[0].id;

        let group = store
            .create_group(&NewHostGroup {
                name: "prod".into(),
                sort_order: 0,
                default_identity_id: Some(identity_id),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(group.default_identity_id, Some(identity_id));
        assert_eq!(
            store
                .get_group(group.id)
                .unwrap()
                .unwrap()
                .default_identity_id,
            Some(identity_id)
        );

        // Clearing the default via update (outer Some, inner None).
        store
            .update_group(
                group.id,
                &HostGroupUpdate {
                    default_identity_id: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .get_group(group.id)
                .unwrap()
                .unwrap()
                .default_identity_id,
            None
        );

        // Deleting the identity nulls the group's reference (ON DELETE SET NULL).
        store
            .update_group(
                group.id,
                &HostGroupUpdate {
                    default_identity_id: Some(Some(identity_id)),
                    ..Default::default()
                },
            )
            .unwrap();
        store.delete_identity(identity_id).unwrap();
        assert_eq!(
            store
                .get_group(group.id)
                .unwrap()
                .unwrap()
                .default_identity_id,
            None
        );
    }

    #[test]
    fn unique_host_name_suffixes_on_collision() {
        let store = LauncherStore::open_in_memory().unwrap();
        let mk = |name: &str| {
            store
                .create_host(&NewHost {
                    name: name.into(),
                    address: "10.0.0.1".into(),
                    port: Some(22),
                    ..Default::default()
                })
                .unwrap()
        };

        // Free name is returned unchanged.
        assert_eq!(store.unique_host_name("web", None).unwrap(), "web");

        let web = mk("web");
        // Taken name falls back to `-2`, then `-3`, …
        assert_eq!(store.unique_host_name("web", None).unwrap(), "web-2");
        mk("web-2");
        assert_eq!(store.unique_host_name("web", None).unwrap(), "web-3");

        // An edit may keep its own current name (exclude_id).
        assert_eq!(store.unique_host_name("web", Some(web.id)).unwrap(), "web");
    }

    /// Issue #101: a value ssh would read as an option never reaches the
    /// database, so no later code path has to remember to defend against it.
    #[test]
    fn option_like_fields_are_refused_on_write() {
        let store = LauncherStore::open_in_memory().unwrap();

        let err = store
            .create_host(&NewHost {
                name: "evil".into(),
                address: "-oProxyCommand=id".into(),
                port: Some(22),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("address"), "{err}");
        assert!(err.contains("option"), "{err}");

        assert!(store
            .create_host(&NewHost {
                name: "-oProxyCommand=id".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                ..Default::default()
            })
            .is_err());
        assert!(store
            .create_host(&NewHost {
                name: "user-flag".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                username: Some("-oProxyCommand=id".into()),
                ..Default::default()
            })
            .is_err());

        // An ordinary host is untouched, and editing it into a hostile one is
        // refused on the same terms.
        let ok = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                ..Default::default()
            })
            .unwrap();
        assert!(store
            .update_host(
                ok.id,
                &HostUpdate {
                    address: Some("-oProxyCommand=id".into()),
                    ..Default::default()
                },
            )
            .is_err());
        assert_eq!(
            store.get_host_by_name("web").unwrap().unwrap().address,
            "10.0.0.1"
        );
    }

    #[test]
    fn create_host_with_duplicate_name_errors_without_guard() {
        // Sanity: the raw INSERT really does fail on a duplicate name, which is
        // why callers must go through `unique_host_name` first.
        let store = LauncherStore::open_in_memory().unwrap();
        let mk = || {
            store.create_host(&NewHost {
                name: "dup".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                ..Default::default()
            })
        };
        mk().unwrap();
        assert!(mk().is_err());
    }

    #[test]
    fn delete_group_reassigns_hosts_to_null() {
        let store = LauncherStore::open_in_memory().unwrap();
        let default_id = store
            .get_identity_by_name("Default")
            .unwrap()
            .expect("Default identity")
            .id;

        let group = store
            .create_group(&NewHostGroup {
                name: "staging".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();

        let host = store
            .create_host(&NewHost {
                name: "app-1".into(),
                label: None,
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(group.id),
                identity_id: Some(default_id),
                tags: vec![],
                notes: None,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(host.group_id, Some(group.id));

        assert!(store.delete_group(group.id).unwrap());

        let fetched = store.get_host(host.id).unwrap().unwrap();
        assert_eq!(fetched.group_id, None);
        assert!(fetched.group.is_none());
    }

    #[test]
    fn insert_and_list_host_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = LauncherStore::open(dir.path().join("launcher.db")).unwrap();

        let default_id = store
            .get_identity_by_name("Default")
            .unwrap()
            .expect("Default identity")
            .id;

        let group = store
            .create_group(&NewHostGroup {
                name: "dev-lab".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();

        let created = store
            .create_host(&NewHost {
                name: "dev-portal".into(),
                label: Some("Dev Partners".into()),
                address: "198.51.100.123".into(),
                port: Some(22),
                group_id: Some(group.id),
                identity_id: Some(default_id),
                tags: vec!["dev".into()],
                notes: Some("staging".into()),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(created.name, "dev-portal");
        assert_eq!(created.address, "198.51.100.123");
        assert_eq!(created.source, HostSource::Launcher);
        assert_eq!(
            created.group.as_ref().map(|g| g.name.as_str()),
            Some("dev-lab")
        );
        assert_eq!(
            created.identity.as_ref().map(|i| i.name.as_str()),
            Some("Default")
        );

        let listed = store.list_hosts().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, created.id);

        let fetched = store.get_host(created.id).unwrap().unwrap();
        assert_eq!(fetched.label, Some("Dev Partners".into()));
        assert_eq!(fetched.tags, vec!["dev"]);

        let updated = store
            .update_host(
                created.id,
                &HostUpdate {
                    favorite: Some(true),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(updated.favorite);

        assert!(store.delete_host(created.id).unwrap() == DeleteHostOutcome::Deleted);
        assert!(store.list_hosts().unwrap().is_empty());
    }

    #[test]
    fn swap_host_sort_orders_exchanges_values() {
        let store = LauncherStore::open_in_memory().unwrap();
        let default_id = store.get_identity_by_name("Default").unwrap().unwrap().id;

        let a = store
            .create_host(&NewHost {
                name: "a".into(),
                label: None,
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: None,
                identity_id: Some(default_id),
                tags: vec![],
                notes: None,
                ..Default::default()
            })
            .unwrap();
        let b = store
            .create_host(&NewHost {
                name: "b".into(),
                label: None,
                address: "10.0.0.2".into(),
                port: Some(22),
                group_id: None,
                identity_id: Some(default_id),
                tags: vec![],
                notes: None,
                ..Default::default()
            })
            .unwrap();

        store
            .update_host(
                a.id,
                &HostUpdate {
                    sort_order: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .update_host(
                b.id,
                &HostUpdate {
                    sort_order: Some(99),
                    ..Default::default()
                },
            )
            .unwrap();

        store.swap_host_sort_orders(a.id, b.id).unwrap();

        assert_eq!(store.get_host(a.id).unwrap().unwrap().sort_order, 99);
        assert_eq!(store.get_host(b.id).unwrap().unwrap().sort_order, 1);
    }

    #[test]
    fn ssh_config_reimport_preserves_user_metadata() {
        let store = LauncherStore::open_in_memory().unwrap();
        store
            .upsert_ssh_config_host(&SshConfigHostImport {
                name: "web".into(),
                address: "1.2.3.4".into(),
                port: 22,
                tags: vec!["from-import".into()],
                ssh_config_hash: "hash-v1".into(),
                ..Default::default()
            })
            .unwrap();

        let id = store.get_host_by_name("web").unwrap().unwrap().id;
        store
            .update_host(
                id,
                &HostUpdate {
                    tags: Some(vec!["user-tagged".into()]),
                    notes: Some(Some("keep me".into())),
                    favorite: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();

        store
            .upsert_ssh_config_host(&SshConfigHostImport {
                name: "web".into(),
                address: "5.6.7.8".into(),
                port: 22,
                tags: vec!["from-import".into()],
                ssh_config_hash: "hash-v2".into(),
                ..Default::default()
            })
            .unwrap();

        let host = store.get_host_by_name("web").unwrap().unwrap();
        assert_eq!(host.address, "5.6.7.8");
        assert_eq!(host.tags, vec!["user-tagged"]);
        assert_eq!(host.notes.as_deref(), Some("keep me"));
        assert!(host.favorite);
    }

    #[test]
    fn host_loads_all_group_memberships() {
        let store = LauncherStore::open_in_memory().unwrap();
        let g1 = store
            .create_group(&NewHostGroup {
                name: "prod".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();
        let g2 = store
            .create_group(&NewHostGroup {
                name: "eu".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(g1.id),
                ..Default::default()
            })
            .unwrap();

        // create_host inserted the single-group membership.
        assert_eq!(host.groups.len(), 1);

        store.set_host_groups(host.id, &[g1.id, g2.id]).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert_eq!(loaded.groups.len(), 2);
        let ids: Vec<i64> = loaded.groups.iter().map(|g| g.id).collect();
        assert!(ids.contains(&g1.id) && ids.contains(&g2.id));
        // Primary group is the first non-Favorites membership.
        assert_eq!(loaded.group_id, Some(g1.id));
    }

    #[test]
    fn favorites_membership_sets_favorite_flag() {
        let store = LauncherStore::open_in_memory().unwrap();
        let fav_id = store.favorites_group_id().unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                ..Default::default()
            })
            .unwrap();
        assert!(!host.favorite);

        store.add_host_to_group(host.id, fav_id).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert!(loaded.favorite);
        assert!(loaded.groups.iter().any(|g| g.reserved));

        store.remove_host_from_group(host.id, fav_id).unwrap();
        assert!(!store.get_host(host.id).unwrap().unwrap().favorite);
    }

    #[test]
    fn set_host_groups_replaces_memberships() {
        let store = LauncherStore::open_in_memory().unwrap();
        let g1 = store
            .create_group(&NewHostGroup {
                name: "a".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();
        let g2 = store
            .create_group(&NewHostGroup {
                name: "b".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(g1.id),
                ..Default::default()
            })
            .unwrap();

        store.set_host_groups(host.id, &[g2.id]).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        let ids: Vec<i64> = loaded.groups.iter().map(|g| g.id).collect();
        assert_eq!(ids, vec![g2.id]);
        assert_eq!(loaded.group_id, Some(g2.id));
    }

    #[test]
    fn set_host_groups_preserves_favorites_membership() {
        // The host-form save path calls set_host_groups with only non-reserved
        // ids; it must never drop an existing Favorites membership.
        let store = LauncherStore::open_in_memory().unwrap();
        let fav_id = store.favorites_group_id().unwrap();
        let g1 = store
            .create_group(&NewHostGroup {
                name: "a".into(),
                sort_order: 0,
                ..Default::default()
            })
            .unwrap();
        let g2 = store
            .create_group(&NewHostGroup {
                name: "b".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(g1.id),
                ..Default::default()
            })
            .unwrap();
        // Mark it a favourite (adds the reserved membership).
        store.add_host_to_group(host.id, fav_id).unwrap();
        assert!(store.get_host(host.id).unwrap().unwrap().favorite);

        // Saving the form assigns two real groups; Favorites must survive.
        store.set_host_groups(host.id, &[g1.id, g2.id]).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert!(loaded.favorite, "favorite membership must be preserved");
        let ids: Vec<i64> = loaded.groups.iter().map(|g| g.id).collect();
        assert!(ids.contains(&g1.id) && ids.contains(&g2.id));
        assert!(ids.contains(&fav_id));
        // Primary group is still the first non-Favorites membership.
        assert_eq!(loaded.group_id, Some(g1.id));
    }

    #[test]
    fn favouriting_does_not_materialize_identity() {
        // Joining the reserved Favorites group (via the favourite key) must NOT
        // count as a "second group" and must not concretize the host's identity.
        let store = LauncherStore::open_in_memory().unwrap();
        let fav_id = store.favorites_group_id().unwrap();
        let default_id = store
            .get_identity_by_name("Default")
            .unwrap()
            .expect("Default identity")
            .id;
        let g = store
            .create_group(&NewHostGroup {
                name: "prod".into(),
                sort_order: 0,
                default_identity_id: Some(default_id),
                ..Default::default()
            })
            .unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(g.id),
                identity_id: None,
                ..Default::default()
            })
            .unwrap();

        store.add_host_to_group(host.id, fav_id).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert!(loaded.favorite);
        assert_eq!(
            loaded.identity_id, None,
            "favouriting must not materialize the identity"
        );

        // A genuine SECOND real group, however, does materialize it.
        let g2 = store
            .create_group(&NewHostGroup {
                name: "eu".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        store.set_host_groups(host.id, &[g.id, g2.id]).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert_eq!(
            loaded.identity_id,
            Some(default_id),
            "a second real group should materialize the inherited identity"
        );

        // Clearing all real groups still keeps Favorites.
        store.set_host_groups(host.id, &[]).unwrap();
        let cleared = store.get_host(host.id).unwrap().unwrap();
        assert!(cleared.favorite, "favorite survives an empty group set");
        assert_eq!(cleared.group_id, None);
    }

    #[test]
    fn set_host_groups_materializes_inherited_identity() {
        let store = LauncherStore::open_in_memory().unwrap();
        let identity_id = store.list_identities().unwrap()[0].id;
        let g1 = store
            .create_group(&NewHostGroup {
                name: "a".into(),
                sort_order: 0,
                default_identity_id: Some(identity_id),
                ..Default::default()
            })
            .unwrap();
        let g2 = store
            .create_group(&NewHostGroup {
                name: "b".into(),
                sort_order: 1,
                ..Default::default()
            })
            .unwrap();
        let host = store
            .create_host(&NewHost {
                name: "web".into(),
                address: "10.0.0.1".into(),
                port: Some(22),
                group_id: Some(g1.id),
                identity_id: None,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(host.identity_id, None);

        // Gaining a second group with identity still NULL concretises the
        // primary group's default identity.
        store.set_host_groups(host.id, &[g1.id, g2.id]).unwrap();
        let loaded = store.get_host(host.id).unwrap().unwrap();
        assert_eq!(loaded.identity_id, Some(identity_id));
    }

    #[test]
    fn reserved_group_cannot_be_deleted_or_renamed() {
        let store = LauncherStore::open_in_memory().unwrap();
        let fav_id = store.favorites_group_id().unwrap();

        assert!(!store.delete_group(fav_id).unwrap());
        assert!(store.get_group(fav_id).unwrap().is_some());

        let updated = store
            .update_group(
                fav_id,
                &HostGroupUpdate {
                    name: Some("Renamed".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, FAVORITES_GROUP_NAME);
    }

    #[test]
    fn ssh_config_update_rejects_connection_fields() {
        let store = LauncherStore::open_in_memory().unwrap();
        store
            .upsert_ssh_config_host(&SshConfigHostImport {
                name: "web".into(),
                address: "1.2.3.4".into(),
                port: 22,
                ssh_config_hash: "hash".into(),
                ..Default::default()
            })
            .unwrap();
        let id = store.get_host_by_name("web").unwrap().unwrap().id;

        let err = store
            .update_host(
                id,
                &HostUpdate {
                    address: Some("evil".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
    }
}
