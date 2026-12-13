use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use super::migrate::now_ts;
use super::types::{NewTunnel, Tunnel, TunnelType};
use super::LauncherStore;

impl LauncherStore {
    pub fn create_tunnel(&self, t: &NewTunnel) -> Result<i64> {
        self.with_conn(|conn| create_tunnel_on(conn, t))
    }

    pub fn list_tunnels(&self) -> Result<Vec<Tunnel>> {
        self.with_conn(list_tunnels_on)
    }
    pub fn delete_tunnel(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| delete_tunnel_on(conn, id))
    }

    /// Replace tunnel `id`'s definition in place, keeping its id and
    /// `created_at`. One statement: a failure leaves the old definition.
    /// `false` when no such tunnel exists.
    pub fn update_tunnel(&self, id: i64, t: &NewTunnel) -> Result<bool> {
        self.with_conn(|conn| {
            let affected = conn.execute(
                "UPDATE tunnels SET host_id = ?1, tunnel_type = ?2, local_port = ?3,
                     remote_host = ?4, remote_port = ?5, label = ?6, auto_connect = ?7,
                     updated_at = ?8
                 WHERE id = ?9",
                params![
                    t.host_id,
                    t.tunnel_type.as_str(),
                    t.local_port as i64,
                    t.remote_host,
                    t.remote_port as i64,
                    t.label,
                    t.auto_connect as i64,
                    now_ts(),
                    id,
                ],
            )?;
            Ok(affected > 0)
        })
    }

    pub fn get_tunnel(&self, id: i64) -> Result<Option<Tunnel>> {
        self.with_conn(|conn| {
            conn.prepare(
                "SELECT id, host_id, tunnel_type, local_port, remote_host, remote_port, label, auto_connect, created_at, updated_at
                 FROM tunnels WHERE id = ?1",
            )?
            .query_row(params![id], row_to_tunnel)
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn find_tunnels_by_label(&self, label: &str) -> Result<Vec<Tunnel>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, host_id, tunnel_type, local_port, remote_host, remote_port, label, auto_connect, created_at, updated_at
                 FROM tunnels WHERE label = ?1",
            )?;
            let rows = stmt.query_map(params![label], row_to_tunnel)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    pub fn find_tunnels_by_local_port(&self, port: u16) -> Result<Vec<Tunnel>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, host_id, tunnel_type, local_port, remote_host, remote_port, label, auto_connect, created_at, updated_at
                 FROM tunnels WHERE local_port = ?1",
            )?;
            let rows = stmt.query_map(params![port as i64], row_to_tunnel)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }
}
/// Connection-level tunnel list (caller holds the transaction).
pub(super) fn list_tunnels_on(conn: &rusqlite::Connection) -> Result<Vec<Tunnel>> {
    let mut stmt = conn.prepare(
        "SELECT id, host_id, tunnel_type, local_port, remote_host, remote_port, label, auto_connect, created_at, updated_at
         FROM tunnels ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Tunnel {
            id: row.get(0)?,
            host_id: row.get(1)?,
            tunnel_type: TunnelType::parse_db(row.get::<_, String>(2)?.as_str()),
            local_port: u16::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
            remote_host: row.get(4)?,
            remote_port: u16::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
            label: row.get(6)?,
            auto_connect: row.get::<_, i64>(7)? != 0,
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}
/// Connection-level tunnel insert for multi-statement transfers: the caller
/// holds the transaction (see `store::transfer::apply_transfer_plan`).
pub(super) fn create_tunnel_on(conn: &rusqlite::Connection, t: &NewTunnel) -> Result<i64> {
    let now = now_ts();
    conn.execute(
        "INSERT INTO tunnels (host_id, tunnel_type, local_port, remote_host, remote_port, label, auto_connect, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            t.host_id,
            t.tunnel_type.as_str(),
            t.local_port as i64,
            t.remote_host,
            t.remote_port as i64,
            t.label,
            t.auto_connect as i64,
            now,
            now,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Connection-level tunnel delete (caller holds the transaction).
pub(super) fn delete_tunnel_on(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
    let affected = conn.execute("DELETE FROM tunnels WHERE id = ?1", params![id])?;
    Ok(affected > 0)
}

/// Detach every tunnel of `host_id` (caller holds the transaction). A transfer
/// move calls it before deleting the host, so a tunnel the plan does not carry
/// survives as host-less instead of vanishing through `ON DELETE CASCADE`.
/// `auto_connect` is cleared: without a host the keep-alive loop could only
/// fail on it every cycle.
pub(super) fn detach_tunnels_of_host_on(conn: &rusqlite::Connection, host_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE tunnels SET host_id = NULL, auto_connect = 0 WHERE host_id = ?1",
        params![host_id],
    )?;
    Ok(())
}

fn row_to_tunnel(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tunnel> {
    Ok(Tunnel {
        id: row.get(0)?,
        host_id: row.get(1)?,
        tunnel_type: TunnelType::parse_db(row.get::<_, String>(2)?.as_str()),
        local_port: u16::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        remote_host: row.get(4)?,
        remote_port: u16::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        label: row.get(6)?,
        auto_connect: row.get::<_, i64>(7)? != 0,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_crud() {
        let store = LauncherStore::open_in_memory().unwrap();
        let id = store
            .create_tunnel(&NewTunnel {
                host_id: None,
                tunnel_type: TunnelType::Local,
                local_port: 5432,
                remote_host: "localhost".into(),
                remote_port: 5432,
                label: Some("postgres".into()),
                auto_connect: false,
            })
            .unwrap();

        let tunnels = store.list_tunnels().unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, id);
        assert_eq!(tunnels[0].local_port, 5432);
        assert_eq!(tunnels[0].label.as_deref(), Some("postgres"));

        store.delete_tunnel(id).unwrap();
        assert!(store.list_tunnels().unwrap().is_empty());
    }

    #[test]
    fn auto_connect_roundtrip() {
        let store = LauncherStore::open_in_memory().unwrap();
        let host_id = store
            .create_host(&crate::store::NewHost::launcher("h1", "10.0.0.1"))
            .unwrap()
            .id;
        let id = store
            .create_tunnel(&NewTunnel {
                host_id: Some(host_id),
                tunnel_type: TunnelType::Local,
                local_port: 9090,
                remote_host: "localhost".into(),
                remote_port: 80,
                label: Some("db".into()),
                auto_connect: true,
            })
            .unwrap();
        let listed = store.list_tunnels().unwrap();
        let t = listed.iter().find(|t| t.id == id).unwrap();
        assert!(t.auto_connect);
    }
}
