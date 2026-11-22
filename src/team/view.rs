//! Shared hosts as a read-only view, and how a typed name finds one (design
//! 5.4 "Names").
//!
//! A [`SharedHost`] is deliberately not a [`crate::store::ManagedHost`]: it has
//! no `id`, no conversion to one and no `Deref`, so a shared host cannot slip
//! into code that reads a personal keyring entry, transfers secrets or writes a
//! personal row. Nothing here opens a `PasswordStore`.
//!
//! ```compile_fail
//! // `SharedHost` has no conversion to a personal row.
//! fn f(s: sshub::team::view::SharedHost) -> sshub::store::ManagedHost {
//!     sshub::store::ManagedHost::from(s)
//! }
//! ```
//!
//! ```compile_fail
//! // ... and no local row id, which is what `host:<id>` keyring keys are made of.
//! fn f(s: &sshub::team::view::SharedHost) -> i64 {
//!     s.id
//! }
//! ```

use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use sshub_sync_proto::team::ids::uid_tag_matches;
use sshub_sync_proto::team::{DomainId, ShareId, TeamId};
use sshub_sync_proto::uid::{uid_hex, Uid};

use crate::credentials::{PersonalHostId, PersonalIdentityId};
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::team::{domain, roster, words};

/// The effective values of a shared host: its own fields with the defaults of
/// its groups applied (the same resolution a personal host gets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedHostFields {
    pub address: String,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub proxy_jump: Option<String>,
    pub forward_agent: Option<bool>,
    pub remote_command: Option<String>,
    pub transport: Option<String>,
    pub environment: Option<String>,
    pub tags: Vec<String>,
    pub notes: Option<String>,
    pub os_icon: Option<String>,
    pub label: Option<String>,
    pub pin: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
pub struct SharedHost {
    pub team: TeamId,
    pub share: ShareId,
    pub host_uid: Uid,
    pub space_name: String,
    pub name: String,
    pub fields: SharedHostFields,
    /// Member name of the device that created the host, `unknown` when no
    /// member device matches the uid.
    pub added_by: String,
    /// Local clock of the first time this device saw the host, 0 when unrecorded.
    pub first_seen: i64,
}

/// What a session opens: a personal row, or a shared host by uid. The shared
/// arm carries no local id and so can never reach `host_key`/`identity_key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionTarget {
    Personal {
        host_id: PersonalHostId,
        identity_id: Option<PersonalIdentityId>,
    },
    Shared {
        domain: DomainId,
        host_uid: Uid,
    },
}

#[allow(clippy::large_enum_variant)] // the contract shape; one value per lookup
#[derive(Clone, Debug)]
pub enum NameResolution {
    /// A personal host or ssh-config alias; the personal name as stored.
    Personal(String),
    Shared(SharedHost),
    /// Every holder of the typed name; the caller prints [`ambiguous_message`].
    Ambiguous(Vec<SharedHost>),
    None,
}

/// `space/name` as the user types it.
pub fn display_name(h: &SharedHost) -> String {
    format!("{}/{}", h.space_name, h.name)
}

/// First 8 hex characters of a uid, enough to tell two holders apart on screen.
fn uid8(uid: &Uid) -> String {
    uid_hex(uid)[..8].to_string()
}

/// `<name> is ambiguous: <space>/<name> (<uid8>) by <member>, ...`; the caller prefixes its verb (`host show: ...`).
pub fn ambiguous_message(name: &str, holders: &[SharedHost]) -> String {
    let list: Vec<String> = holders
        .iter()
        .map(|h| {
            format!(
                "{} ({}) by {}",
                display_name(h),
                uid8(&h.host_uid),
                h.added_by
            )
        })
        .collect();
    format!("{name} is ambiguous: {}", list.join(", "))
}

/// The spaces the invite that added `device` named (the member list records them with the
/// invite, and the invite's `used_by` is the op that added this device).
fn admitted_spaces(roster_db: &LauncherStore, device: &str) -> Result<Vec<ShareId>> {
    let texts: Vec<String> = roster_db.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT i.spaces FROM team_invites i JOIN team_members m ON m.added_op = i.used_by \
             WHERE m.device_id = ?1 AND m.state = 'active'",
        )?;
        let rows = st.query_map(params![device], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })?;
    Ok(texts
        .iter()
        .flat_map(|t| t.split(','))
        .filter_map(|h| DomainId::parse(h).ok())
        .collect())
}

/// The spaces of `team` that `device` may see by name (space isolation): an
/// owner or admin sees every space of the member list; anyone else only the
/// spaces the invite named, or whose database is on this computer AND lists
/// this device as an active member. The member list itself carries every space name, so this is
/// what every listing verb and screen goes through, never `roster::spaces`.
pub fn visible_spaces(
    paths: &ProfilePaths,
    team: &TeamId,
    roster_db: &LauncherStore,
    device: &str,
) -> Result<Vec<roster::SpaceRow>> {
    let all = roster::spaces(roster_db)?;
    if matches!(
        roster::role_of(roster_db, &device.to_string())?,
        Some(sshub_sync_proto::team::Role::Owner | sshub_sync_proto::team::Role::Admin)
    ) {
        return Ok(all);
    }
    let admitted = admitted_spaces(roster_db, device)?;
    let present = domain::list(paths, team)?;
    let mut out = Vec::new();
    for space in all {
        // Admitted by the invite this device joined with: usable at once, before the first sync
        // has brought the space database and the member row of the space.
        if admitted.contains(&space.share) {
            out.push(space);
            continue;
        }
        if !present
            .iter()
            .any(|(id, kind)| *id == space.share && *kind == DomainKind::Share)
        {
            continue;
        }
        let db = domain::open(paths, team, &space.share, DomainKind::Share)?;
        let held = roster::space_members(&db)?
            .iter()
            .any(|m| m.device == device && matches!(m.state, roster::MemberState::Active));
        if held {
            out.push(space);
        }
    }
    Ok(out)
}

/// Every host of every space of every team on this profile, sorted by space
/// then name. Reads the databases only.
pub fn shared_hosts(paths: &ProfilePaths) -> Result<Vec<SharedHost>> {
    let mut out = Vec::new();
    for team in domain::teams(paths)? {
        let roster_db = domain::open(paths, &team, &team, DomainKind::Roster)
            .with_context(|| format!("open the member list of team {}", team.hex()))?;
        // Every member device, removed ones too: a host stays attributed to
        // the person who made it after he is gone.
        let members = roster::members(&roster_db)?;
        let present = domain::list(paths, &team)?;
        for space in roster::spaces(&roster_db)? {
            if space.state != "active" {
                continue;
            }
            // A space nobody has synced yet has no database file; do not make one.
            if !present
                .iter()
                .any(|(id, kind)| *id == space.share && *kind == DomainKind::Share)
            {
                continue;
            }
            // `open_share` would also re-check the ShareCreate and copy the
            // genesis (a write); the Applied state was just read from the same
            // derived table, so the plain open is enough for a read-only view.
            let share_db = domain::open(paths, &team, &space.share, DomainKind::Share)
                .with_context(|| format!("open space {}", space.name))?;
            // The seeded rows (Default identity, Favorites group) are not hosts:
            // `list_hosts` never returns them, nothing to filter here.
            for host in share_db.list_hosts()? {
                let Some(host_uid) = share_db.host_uid(host.id)? else {
                    continue;
                };
                let resolved = share_db.resolve_fields(&host)?;
                let pin = pin_of(&share_db, &host_uid)?;
                let added_by = members
                    .iter()
                    .find(|m| uid_tag_matches(&host_uid, &m.device))
                    .map_or_else(|| "unknown".to_string(), |m| m.member_name.clone());
                let first_seen = share_db.with_conn(|c| {
                    Ok(c.query_row(
                        "SELECT first_seen FROM team_first_seen WHERE host_uid = ?1",
                        params![&host_uid[..]],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0))
                })?;
                out.push(SharedHost {
                    team,
                    share: space.share,
                    host_uid,
                    space_name: space.name.clone(),
                    name: host.name.clone(),
                    fields: SharedHostFields {
                        address: host.address.clone(),
                        port: Some(resolved.port),
                        username: resolved.username,
                        proxy_jump: resolved.proxy_jump,
                        forward_agent: Some(resolved.forward_agent),
                        remote_command: host.remote_command.clone(),
                        transport: Some(resolved.transport.label().to_string()),
                        environment: host.environment.clone(),
                        tags: host.tags.clone(),
                        notes: host.notes.clone(),
                        os_icon: host.os_icon.clone(),
                        label: host.label.clone(),
                        pin,
                    },
                    added_by,
                    first_seen,
                });
            }
        }
    }
    out.sort_by(|a, b| {
        (&a.space_name, &a.name, a.host_uid).cmp(&(&b.space_name, &b.name, b.host_uid))
    });
    Ok(out)
}

fn pin_of(share_db: &LauncherStore, uid: &Uid) -> Result<Option<[u8; 32]>> {
    let raw = share_db.with_conn(|c| {
        Ok(c.query_row(
            "SELECT fp FROM team_pins WHERE host_uid = ?1",
            params![&uid[..]],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?)
    })?;
    raw.map(|v| {
        <[u8; 32]>::try_from(v).map_err(|_| anyhow::anyhow!("stored host key fingerprint length"))
    })
    .transpose()
}

/// `space/host` split on the FIRST `/`; `None` for anything that cannot be a
/// qualified shared name (no `/`, an empty part, or a `user@host` string).
pub fn parse_qualified(s: &str) -> Option<(&str, &str)> {
    if s.contains('@') {
        return None;
    }
    let (space, host) = s.split_once('/')?;
    (!space.is_empty() && !host.is_empty()).then_some((space, host))
}

fn outcome(mut holders: Vec<SharedHost>) -> NameResolution {
    match holders.len() {
        0 => NameResolution::None,
        1 => NameResolution::Shared(holders.remove(0)),
        _ => NameResolution::Ambiguous(holders),
    }
}

/// Design 5.4 "Names". `personal_names` holds the names of personal hosts and
/// ssh-config aliases. They win on the WHOLE string, so a personal `ops/db1`
/// beats the shared host `db1` of space `ops`. A string with `@` is never a
/// shared host. The short form resolves only when `interactive`, no personal
/// name equals it, and exactly one shared host holds it; two or more holders
/// are `Ambiguous`, interactive or not. A database that cannot be read resolves to nothing
/// (fails closed).
pub fn resolve_name(
    paths: &ProfilePaths,
    personal_names: &[String],
    name: &str,
    interactive: bool,
) -> NameResolution {
    if personal_names.iter().any(|p| p == name) {
        return NameResolution::Personal(name.to_string());
    }
    if name.contains('@') {
        return NameResolution::None;
    }
    let qualified = parse_qualified(name);
    let Ok(all) = shared_hosts(paths) else {
        return NameResolution::None;
    };
    let holders: Vec<SharedHost> = all
        .into_iter()
        .filter(|h| match qualified {
            Some((space, host)) => h.space_name == space && h.name == host,
            None => h.name == name,
        })
        .collect();
    // A script never reaches a shared host by its short name, but two holders are still said out
    // loud (`db1 is ambiguous`, listing both) instead of a bare "not found".
    if qualified.is_none() && !interactive && holders.len() < 2 {
        return NameResolution::None;
    }
    outcome(holders)
}

/// For verbs that refuse team servers: `Err(text)` when `name` is a shared
/// host (qualified, or ambiguous between shared hosts) and no personal name
/// matches it; `Ok` otherwise. The short form is never a shared host here, a
/// script must use the qualified form.
pub fn feature_guard(
    paths: &ProfilePaths,
    personal_names: &[String],
    name: &str,
    feature: &str,
) -> Result<(), String> {
    match resolve_name(paths, personal_names, name, false) {
        NameResolution::Shared(_) | NameResolution::Ambiguous(_) => {
            Err(words::team_feature_off(feature))
        }
        NameResolution::Personal(_) | NameResolution::None => Ok(()),
    }
}
