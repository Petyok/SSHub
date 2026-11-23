//! Per-team database files and keys (plan 3.5): the one place that builds a team path or opens a
//! team database. Every id is a parsed [`DomainId`] before a path is built.

use anyhow::{bail, ensure, Context, Result};
use rusqlite::OptionalExtension;
use std::path::PathBuf;

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::sync::identity_store::load_or_init_identity_at;
use sshub_sync_proto::team::{DomainId, ShareId, TeamId};

/// `<profile root>/teams/<hex16>`; the roster is `roster.db`, a space `share-<hex16>.db`.
pub fn team_dir(paths: &ProfilePaths, team: &TeamId) -> PathBuf {
    paths.root.join("teams").join(team.hex())
}

/// Every team directory of the profile whose name is a domain id (anything else is ignored).
pub fn teams(paths: &ProfilePaths) -> Result<Vec<TeamId>> {
    let dir = paths.root.join("teams");
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| DomainId::parse(n).ok())
        {
            out.push(id);
        }
    }
    out.sort();
    Ok(out)
}

/// The domains of a team that have a database file: the roster (domain id = team id) and every space.
pub fn list(paths: &ProfilePaths, team: &TeamId) -> Result<Vec<(DomainId, DomainKind)>> {
    let dir = team_dir(paths, team);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == "roster.db" {
            out.push((*team, DomainKind::Roster));
        } else if let Some(id) = name
            .strip_prefix("share-")
            .and_then(|n| n.strip_suffix(".db"))
            .and_then(|n| DomainId::parse(n).ok())
        {
            out.push((id, DomainKind::Share));
        }
    }
    out.sort_by_key(|(id, kind)| (*kind != DomainKind::Roster, *id));
    Ok(out)
}

fn db_path(
    paths: &ProfilePaths,
    team: &TeamId,
    domain: &DomainId,
    kind: DomainKind,
) -> Result<PathBuf> {
    let dir = team_dir(paths, team);
    match kind {
        DomainKind::Personal => {
            bail!("a team database is a roster or a space, not the personal ring")
        }
        DomainKind::Roster => {
            ensure!(domain == team, "the roster domain id is the team id");
            Ok(dir.join("roster.db"))
        }
        DomainKind::Share => {
            ensure!(domain != team, "a space id must differ from the team id");
            Ok(dir.join(format!("share-{}.db", domain.hex())))
        }
    }
}

/// `<team_dir>/roster.db` or `share-<hex16>.db`: `LauncherStore::open` (0600 file, 0700 directory), WAL with
/// a 30 s busy timeout (one chunk is one transaction; the Hub's renderer only reads), and `sync_meta`
/// `{domain, domain_kind, team}`; refuses a file whose meta differs.
/// The team tables (`migrate_team`) are created by the integration line that calls
/// it here; without it a team database has the personal schema plus the meta.
pub fn open(
    paths: &ProfilePaths,
    team: &TeamId,
    domain: &DomainId,
    kind: DomainKind,
) -> Result<LauncherStore> {
    let path = db_path(paths, team, domain, kind)?;
    let store = LauncherStore::open(&path)?;
    store.with_conn(|c| {
        c.pragma_update(None, "journal_mode", "WAL")?;
        crate::team::migrate_team::migrate_team(c)?;
        c.busy_timeout(std::time::Duration::from_secs(30))?;
        let meta = [
            ("domain", domain.hex()),
            (
                "domain_kind",
                kind.meta_str().expect("team kind").to_string(),
            ),
            ("team", team.hex()),
        ];
        for (k, want) in &meta {
            let have: Option<Vec<u8>> = c
                .query_row("SELECT value FROM sync_meta WHERE key = ?1", [k], |r| {
                    r.get(0)
                })
                .optional()?;
            match have {
                Some(h) => ensure!(
                    h == want.as_bytes(),
                    "{} belongs to another {k} than {want}",
                    path.display()
                ),
                None => {
                    c.execute(
                        "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)",
                        rusqlite::params![k, want.as_bytes()],
                    )?;
                }
            }
        }
        Ok(())
    })?;
    Ok(store)
}

/// The roster op hash that created `share` and the device that signed it, when the roster holds that
/// `ShareCreate` applied (an applied op is never above a cut of its signer).
fn roster_share_create(
    roster: &LauncherStore,
    share: &ShareId,
) -> Result<Option<([u8; 32], String)>> {
    use sshub_sync_proto::oplog::{Op, OpBody};
    use sshub_sync_proto::team::TeamOp;
    roster.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT op_hash, canonical, signature FROM sync_ops
             WHERE kind = 'ShareCreate' AND state IN ('applied', 'approved') ORDER BY lamport, device_id, seq",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, Vec<u8>>(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (hash, canonical, sig) in rows {
            let Ok(sig) = <[u8; 64]>::try_from(sig) else { continue };
            let Ok(op) = Op::from_canonical(&canonical, sig) else { continue };
            if matches!(&op.body, OpBody::Team(TeamOp::ShareCreate { share: s, .. }) if s == share) {
                return Ok(<[u8; 32]>::try_from(hash).ok().map(|h| (h, op.device_id.clone())));
            }
        }
        Ok(None)
    })
}

/// Opens a space database. Refuses unless `roster` holds the `ShareCreate` for `share` `Applied` (policy at
/// open, not ingest: the share log is self-contained). `sync_meta` `genesis` is that roster op's hash and
/// `share_creator` the device that signed it: the only device whose seq 1 `ShareCreate` is the share's root.
/// The share log's own genesis op (seq 1, signed by the creator in the share domain) is appended by
/// `roster::space_create` (3.8b) or arrives by sync; this function creates no op.
pub fn open_share(
    paths: &ProfilePaths,
    team: &TeamId,
    share: &ShareId,
    roster: &LauncherStore,
) -> Result<LauncherStore> {
    let Some((genesis, creator)) = roster_share_create(roster, share)? else {
        bail!("the roster has no applied space {}", share.hex());
    };
    let roster_json = roster.with_conn(share_roster_devices_json)?;
    let store = open(paths, team, share, DomainKind::Share)?;
    store.with_conn(|c| {
        for (k, v) in [
            ("genesis", &genesis[..]),
            ("share_creator", creator.as_bytes()),
        ] {
            c.execute(
                "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
                rusqlite::params![k, v],
            )?;
        }
        put_roster_devices(c, &roster_json)?;
        Ok(())
    })?;
    Ok(store)
}

/// `sync_meta` key of a space database: the roster's ACTIVE devices, JSON `[[device, member, role]]` sorted by
/// device (state `active`, not held, not cut, not the relay, not a recovery key). A non-op input of the
/// authority function like `share_creator`: it lets a device the roster already lists as an owner or admin
/// of a member who is a share admin add itself to the space (design 4.3, solo-owner recovery). Missing: the
/// rule never fires.
pub const SHARE_ROSTER_DEVICES: &str = "share_roster_devices";

/// The value of [`SHARE_ROSTER_DEVICES`] for the roster on `roster_conn`.
pub(crate) fn share_roster_devices_json(roster_conn: &rusqlite::Connection) -> Result<String> {
    let mut st = roster_conn.prepare(
        "SELECT device_id, member_id, role FROM team_members
         WHERE state = 'active' AND role <> 'relay' AND is_recovery = 0 ORDER BY device_id, from_seq",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let list: Vec<(String, String, String)> = rows
        .into_iter()
        .map(|(d, m, r)| (d, m.iter().map(|b| format!("{b:02x}")).collect(), r))
        .collect();
    Ok(serde_json::to_string(&list)?)
}

fn put_roster_devices(c: &rusqlite::Connection, json: &str) -> Result<()> {
    let have: Option<Vec<u8>> = c
        .query_row(
            "SELECT value FROM sync_meta WHERE key = ?1",
            [SHARE_ROSTER_DEVICES],
            |r| r.get(0),
        )
        .optional()?;
    if have.as_deref() != Some(json.as_bytes()) {
        c.execute(
            "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![SHARE_ROSTER_DEVICES, json.as_bytes()],
        )?;
    }
    Ok(())
}

/// THE writer of [`SHARE_ROSTER_DEVICES`]: called after a roster settles (`team_settle`, so on a client and on
/// the Hub alike) with the roster's connection; it writes the current value into EVERY `share-*.db` that lies
/// beside the roster file. An in-memory roster has no siblings: nothing to do.
pub(crate) fn publish_roster_devices(roster_conn: &rusqlite::Connection) -> Result<()> {
    let file: Option<String> = roster_conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(dir) = file
        .filter(|f| !f.is_empty())
        .and_then(|f| std::path::Path::new(&f).parent().map(|p| p.to_path_buf()))
    else {
        return Ok(());
    };
    let json = share_roster_devices_json(roster_conn)?;
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_share = name
            .strip_prefix("share-")
            .and_then(|n| n.strip_suffix(".db"))
            .is_some_and(|h| DomainId::parse(h).is_ok());
        if !is_share {
            continue;
        }
        let c = rusqlite::Connection::open(entry.path())
            .with_context(|| format!("opening {}", entry.path().display()))?;
        c.busy_timeout(std::time::Duration::from_secs(30))?;
        put_roster_devices(&c, &json)?;
    }
    Ok(())
}

fn team_key_entry(team: &TeamId) -> String {
    format!("team-key:{}", team.hex())
}

/// `<team_dir>/device.key`, passphrase entry `team-key:<hex16>`; created on first use.
pub fn identity(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<DeviceIdentity> {
    load_or_init_identity_at(
        paths,
        &team_dir(paths, team).join("device.key"),
        &team_key_entry(team),
        store,
    )
}

/// `<profile root>/team-hub/device.key`, passphrase entry `team-hub-key`; created on first use.
pub fn hub_identity(paths: &ProfilePaths, store: &dyn PasswordStore) -> Result<DeviceIdentity> {
    load_or_init_identity_at(
        paths,
        &paths.root.join("team-hub").join("device.key"),
        "team-hub-key",
        store,
    )
}

/// Deletes the team directory, the passphrase entry and `logs/team/<hex16>`. Absent pieces are fine.
pub fn forget(paths: &ProfilePaths, store: &dyn PasswordStore, team: &TeamId) -> Result<()> {
    for dir in [
        team_dir(paths, team),
        paths.root.join("logs").join("team").join(team.hex()),
    ] {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", dir.display())),
        }
    }
    store.delete(&team_key_entry(team))
}

#[cfg(test)]
mod tests;
