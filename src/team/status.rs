//! `sshub team status`: the verdict and the details behind it.
//!
//! Everything is read from local state: the member list database, the
//! space databases that already exist on this device, the last round the
//! sync client recorded, and the receipts the Hub reported. Nothing here
//! talks to the Hub, so the verb works offline.

use anyhow::{anyhow, Result};
use serde::Serialize;
use sshub_sync_proto::limits::TIMESTAMP_SKEW_GRACE_SECS;
use sshub_sync_proto::oplog::DeviceId;
use sshub_sync_proto::team::{Role, TeamId};

use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::team::roster::MemberState;
use crate::team::words::{ago, fmt_time, role_name};
use crate::team::{client, domain, roster, seen, view};

/// Newest removals whose receipts are listed (more is noise on a long-lived
/// team; the older ones were settled long ago).
const RECEIPT_REMOVALS: usize = 5;

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TeamStatus {
    pub verdict: Verdict,
    pub since: Option<i64>,
    pub team: Option<TeamStatusTeam>,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    UpToDate,
    HubUnreachable,
    Removed,
    UpdateNeeded,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TeamStatusTeam {
    pub id: String,
    pub name: String,
    pub role: String,
    pub k: u8,
    /// Only an admin sees it; `null` for everyone else.
    pub k_eff: Option<u8>,
    pub spaces: Vec<SpaceStatus>,
    pub devices: Vec<DeviceStatus>,
    pub last_admin_report: Option<i64>,
    pub admin_lines: Vec<String>,
    /// Lines about THIS device that a person must read: a recovery cut that names it, an admin
    /// role still held. Empty (and absent from the JSON) when there is nothing to say.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub notices: Vec<String>,
    pub receipts: Vec<ReceiptStatus>,
    pub rollback: Option<RollbackNotice>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SpaceStatus {
    pub id: String,
    pub name: String,
    pub hosts: u32,
    pub synced: Option<i64>,
    pub held: u32,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct DeviceStatus {
    pub id: String,
    pub name: String,
    /// The member's name, not an id.
    pub member: String,
    pub recovery: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ReceiptStatus {
    pub removal: String,
    pub reported: u32,
    pub total: u32,
    pub missing: Vec<MissingDevice>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct MissingDevice {
    pub device: String,
    pub name: String,
    pub age: i64,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct RollbackNotice {
    pub domains: Vec<String>,
}

/// The status of `team` on this device.
pub fn collect(paths: &ProfilePaths, team: &TeamId) -> Result<TeamStatus> {
    Ok(collect_with_line(paths, team)?.0)
}

/// [`collect`] plus the one verdict line a terminal prints (the removed state
/// has no `team` object to carry the team name and the admin, so the line is
/// built here, where they are known).
pub fn collect_with_line(paths: &ProfilePaths, team: &TeamId) -> Result<(TeamStatus, String)> {
    let device = this_device(paths, team)?;
    let inputs = client::status_inputs(paths, team)?;
    collect_for(paths, team, &device, crate::store::now_ts(), inputs)
}

/// This device's id. The one place that loads the device key; the keyring is
/// the same one every team verb uses.
fn this_device(paths: &ProfilePaths, team: &TeamId) -> Result<DeviceId> {
    let store = crate::credentials::open_for_profile(paths);
    Ok(domain::identity(paths, store.as_ref(), team)?
        .public()
        .device_id())
}

/// [`collect_with_line`] for a known device, clock and verdict inputs (tests,
/// and callers that already hold them).
pub fn collect_for(
    paths: &ProfilePaths,
    team: &TeamId,
    device: &DeviceId,
    now: i64,
    inputs: client::TeamStatusInputs,
) -> Result<(TeamStatus, String)> {
    let store = domain::open(paths, team, team, DomainKind::Roster)?;
    let policy = roster::policy(&store)?;
    let members = roster::members(&store)?;
    // The sync client owns the verdict rules (removed beats update needed beats
    // unreachable, a verified goodbye counts as removed).

    if inputs.verdict == Verdict::Removed {
        let row = roster::cut_recently(&store, now, i64::MAX)?
            .into_iter()
            .find(|c| &c.device == device);
        let stub = inputs.goodbye.as_deref().and_then(stub_facts);
        // A cut a recovery signed is the one removal that says so: the owner whose live device it
        // hit must hear it, and that the way back is `team recovery reject`, not `forget`.
        let by_recovery = match newest_recovery_cut(&store, device)? {
            Some(at) => Some(at),
            None => inputs
                .goodbye
                .as_deref()
                .and_then(|g| stub_recovery_cut(&store, g, device)),
        };
        if let Some(at) = by_recovery {
            let status = TeamStatus {
                verdict: Verdict::Removed,
                since: Some(at),
                team: None,
            };
            return Ok((status, recovery_cut_text(at)));
        }
        let line = match (&row, &stub) {
            (None, Some((by, at))) => format!(
                "You were removed from {} by {by} on {}: run sshub team forget {}",
                policy.name,
                date_of(*at),
                policy.name
            ),
            _ => match &row {
                Some(c) => format!(
                    "You were removed from {} by {} on {}: run sshub team forget {}",
                    policy.name,
                    c.by_name,
                    date_of(c.at),
                    policy.name
                ),
                None => format!(
                    "You were removed from {}: run sshub team forget {}",
                    policy.name, policy.name
                ),
            },
        };
        let status = TeamStatus {
            verdict: Verdict::Removed,
            since: row.map(|c| c.at).or(stub.map(|(_, at)| at)),
            team: None,
        };
        return Ok((status, line));
    }

    let last = client::last_round(paths, team)?;
    let line = match (inputs.verdict, &last, inputs.since) {
        (Verdict::UpdateNeeded, Some(l), _) => update_line(
            l.update_needed.unwrap_or_default(),
            env!("CARGO_PKG_VERSION"),
            crate::team::team_format(),
            crate::update::install_channel().as_deref(),
        ),
        (Verdict::HubUnreachable, _, Some(since)) => format!(
            "Hub unreachable since {}: nothing to do, you can keep working",
            fmt_time(since)
        ),
        _ => "Up to date".to_string(),
    };
    let synced = last.as_ref().filter(|l| l.ok).map(|l| l.at);

    let role = roster::role_of(&store, device)?
        .ok_or_else(|| anyhow!("this device is not in the member list of {}", policy.name))?;
    let admin = matches!(role, Role::Admin | Role::Owner);

    let hosts = space_statuses(paths, team, &store, device, synced)?;
    let hosts_is_empty = hosts.is_empty() && !roster::spaces(&store)?.is_empty();
    let devices = members
        .iter()
        .filter(|m| m.state == MemberState::Active)
        .map(|m| DeviceStatus {
            id: m.device.to_string(),
            name: m.name.clone(),
            member: m.member_name.clone(),
            recovery: m.is_recovery,
        })
        .collect();
    let admins: Vec<&DeviceId> = members
        .iter()
        .filter(|m| m.state == MemberState::Active && matches!(m.role, Role::Admin | Role::Owner))
        .map(|m| &m.device)
        .collect();

    let (admin_lines, receipts) = if admin {
        (
            admin_lines(&store, &members, admins.len(), policy.k_eff, now)?,
            receipts(&store)?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let rollback = inputs.rollback;

    let status = TeamStatus {
        verdict: inputs.verdict,
        since: inputs.since,
        team: Some(TeamStatusTeam {
            id: team.hex(),
            name: policy.name,
            role: role_name(role).to_string(),
            k: policy.k,
            k_eff: admin.then_some(policy.k_eff),
            spaces: hosts,
            devices,
            last_admin_report: last_admin_report(&store, &admins, now)?,
            admin_lines,
            notices: {
                let mut n = notices(&store, &members, device, hosts_is_empty)?;
                if recovery_pending(paths, team) {
                    n.push(recovery_pending_text(team));
                }
                n
            },
            receipts,
            rollback,
        }),
    };
    Ok((status, line))
}

/// `Update needed: sshub <version>: <command>`. A team format has no release name, so the
/// version is named only when this build already speaks the needed format (`major.minor` of
/// this build); otherwise the exact release is unknown and the line says so instead of
/// guessing one: `a newer sshub that speaks team format <n>`. `<command>` is the update
/// route of the way this sshub was installed.
pub fn update_line(
    needed: u16,
    build_version: &str,
    build_format: u16,
    channel: Option<&str>,
) -> String {
    let who = if needed > build_format {
        format!("a newer sshub that speaks team format {needed}")
    } else {
        let mut parts = build_version.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        format!("sshub {major}.{minor}")
    };
    let command = match channel {
        Some("npm") => "npm install -g sshub",
        Some("cargo") => "cargo install sshub",
        _ => "update sshub the way you installed it",
    };
    format!("Update needed: {who}: {command}")
}

/// Who removed this device and when, from a goodbye stub the sync client already
/// verified against the member list (`admin="<name>"` and `at=<unix>` on line 1).
pub(crate) fn stub_facts(stub: &str) -> Option<(String, i64)> {
    let line = stub.lines().next()?;
    let at = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("at="))?
        .parse()
        .ok()?;
    let by = line.split_once("admin=\"")?.1.split('"').next()?;
    (!by.is_empty()).then(|| (by.to_string(), at))
}

/// `<team dir>/recovery-pending`: the time a recovery phrase was saved here without the Hub having
/// got the registration (the round after it failed). A later round that completed well, after that
/// time, has pushed it; `team status` says so until then.
fn pending_path(paths: &ProfilePaths, team: &TeamId) -> std::path::PathBuf {
    domain::team_dir(paths, team).join("recovery-pending")
}

/// Record (`at = Some`) or clear (`None`) that the registration has not reached the Hub.
pub fn set_recovery_pending(paths: &ProfilePaths, team: &TeamId, at: Option<i64>) -> Result<()> {
    let path = pending_path(paths, team);
    match at {
        Some(t) => std::fs::write(&path, t.to_string())?,
        None => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}

/// The sentence shown while the registration is not on the Hub.
pub fn recovery_pending_text(team: &TeamId) -> String {
    format!(
        "Your recovery phrase is saved on this computer but has not reached the Hub yet, so it cannot be used to recover until it does. It goes out with your next sync: sshub sync-now --team {}.",
        team.hex()
    )
}

/// Still pending: the flag exists and no round completed well after it was set.
fn recovery_pending(paths: &ProfilePaths, team: &TeamId) -> bool {
    let Some(since) = std::fs::read_to_string(pending_path(paths, team))
        .ok()
        .and_then(|t| t.trim().parse::<i64>().ok())
    else {
        return false;
    };
    !client::last_round(paths, team)
        .ok()
        .flatten()
        .is_some_and(|l| l.ok && l.at >= since)
}

/// What this device must be told about itself (plan 3.15): a cut signed by a recovery that names
/// this device and that no `RecoveryReject` answers, and an admin or owner role that is still held.
fn notices(
    store: &LauncherStore,
    members: &[roster::MemberRow],
    device: &DeviceId,
    in_no_space: bool,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    // A member-list device with no space of its own (a recovery-added one has none until an admin
    // adds it) is told what to ask for.
    if in_no_space
        && members
            .iter()
            .any(|m| &m.device == device && m.state != MemberState::Cut)
    {
        out.push(format!(
            "This device is not in any space yet. Ask an admin to run sshub team space add-device {device}."
        ));
    }
    if let Some(at) = newest_recovery_cut(store, device)? {
        out.push(recovery_cut_text(at));
    }
    // A device a recovery added for an admin or owner member holds writer level (state held) until
    // another admin confirms; the role that waits is the highest one its member has elsewhere.
    if let Some(m) = members
        .iter()
        .find(|m| &m.device == device && m.state == MemberState::Held)
    {
        let waiting = members
            .iter()
            .filter(|o| o.member == m.member && matches!(o.role, Role::Admin | Role::Owner))
            .map(|o| o.role)
            .max_by_key(|r| u8::from(*r == Role::Owner));
        if let Some(role) = waiting {
            out.push(format!(
                // ui-words: ok the contract's own sentence for a held admin role (plan 3.15)
                "Your {} role is held until another admin confirms it; that comes with a newer sshub. You can work as a writer meanwhile.",
                role_name(role)
            ));
        }
    }
    Ok(out)
}

/// The time of the newest recovery-signed cut of `device` that no veto answers: lane A's
/// `recovery_cuts_of` is the one reading of the roster for it.
fn newest_recovery_cut(store: &LauncherStore, device: &DeviceId) -> Result<Option<i64>> {
    Ok(crate::team::recovery::recovery_cuts_of(store, device)?
        .into_iter()
        .map(|c| c.at)
        .max())
}

/// The sentence for a cut a recovery signed (plan 3.15).
fn recovery_cut_text(at: i64) -> String {
    format!(
        // ui-words: ok the contract's own sentence for a cut made by a recovery (plan 3.15)
        "This device was cut by a recovery on {}. If you did not do this, run sshub team recovery reject.",
        date_of(at)
    )
}

/// The cutting op inside a goodbye stub the sync client verified (`link=` is the op's canonical
/// bytes followed by its 64-byte signature): its time when it is a `MemberRemove` naming `device`
/// that a RECOVERY device signed (the signer's member row is a recovery device, or it is the
/// registered recovery device of its member). The cut's own `void_recovery` flag is not the test:
/// an ordinary removal sets it too (it ends the member's recovery registration).
pub(crate) fn stub_recovery_cut(
    store: &LauncherStore,
    stub: &str,
    device: &DeviceId,
) -> Option<i64> {
    use sshub_sync_proto::oplog::{Op, OpBody};
    use sshub_sync_proto::team::TeamOp;
    let link = stub.lines().find_map(|l| l.strip_prefix("link="))?;
    let bytes = hex::decode(link.trim()).ok()?;
    let split = bytes.len().checked_sub(64)?;
    let sig = <[u8; 64]>::try_from(&bytes[split..]).ok()?;
    let op = Op::from_canonical(&bytes[..split], sig).ok()?;
    let OpBody::Team(TeamOp::MemberRemove { cuts, .. }) = &op.body else {
        return None;
    };
    if !cuts.iter().any(|c| &c.device == device) {
        return None;
    }
    let by_recovery: bool = store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM team_members WHERE device_id = ?1 AND is_recovery = 1) \
                 OR EXISTS(SELECT 1 FROM team_recovery WHERE recovery_device = ?1)",
                [&op.device_id],
                |r| r.get(0),
            )?)
        })
        .unwrap_or(false);
    by_recovery.then_some(op.timestamp)
}

pub(crate) fn date_of(ts: i64) -> String {
    let t = fmt_time(ts);
    t.split(' ').next().unwrap_or(&t).to_string()
}

fn space_statuses(
    paths: &ProfilePaths,
    team: &TeamId,
    roster_db: &LauncherStore,
    device: &DeviceId,
    synced: Option<i64>,
) -> Result<Vec<SpaceStatus>> {
    let mut out = Vec::new();
    for row in view::visible_spaces(paths, team, roster_db, device)? {
        // A space database appears on first sync; before that the space has no
        // hosts here, and a status call must not create files.
        let file = domain::team_dir(paths, team).join(format!("share-{}.db", row.share.hex()));
        let (hosts, held) = if file.exists() {
            let db = domain::open(paths, team, &row.share, DomainKind::Share)?;
            (db.list_hosts()?.len(), roster::held(&db)?.len())
        } else {
            (0, 0)
        };
        out.push(SpaceStatus {
            id: row.share.hex(),
            name: row.name,
            hosts: hosts as u32,
            synced,
            held: held as u32,
        });
    }
    Ok(out)
}

/// The newest record an admin sent, by the clock this device trusts: the
/// older of the record's own time and when it arrived here (a record dated in
/// the future counts as arrived).
fn last_admin_report(store: &LauncherStore, admins: &[&DeviceId], now: i64) -> Result<Option<i64>> {
    let rows: Vec<(String, i64, i64)> = store.with_conn(|c| {
        let mut stmt = c.prepare("SELECT device_id, ts, received_at FROM team_seen")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })?;
    Ok(rows
        .into_iter()
        .filter(|(d, _, _)| admins.iter().any(|a| a.to_string() == *d))
        .map(|(_, ts, got)| {
            if ts > now + TIMESTAMP_SKEW_GRACE_SECS {
                got
            } else {
                ts.min(got)
            }
        })
        .max())
}

/// Information for admins, never a refusal.
fn admin_lines(
    store: &LauncherStore,
    members: &[roster::MemberRow],
    active_admins: usize,
    k_eff: u8,
    now: i64,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let recovery_devices = members
        .iter()
        .any(|m| m.is_recovery && m.state == MemberState::Active);
    if !recovery_devices && active_admins < 2 {
        lines.push("No recovery phrase and no second admin".to_string());
    }
    lines.push(format!("Admin changes need {k_eff} admins to agree"));
    let (count, last_used): (i64, Option<i64>) = store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*), MAX(last_used) FROM team_recovery",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    if count > 0 {
        lines.push(match last_used {
            Some(at) => format!("Recovery phrase last used {}", ago(now - at)),
            None => "Recovery phrase last used: never".to_string(),
        });
    }
    Ok(lines)
}

fn receipts(store: &LauncherStore) -> Result<Vec<ReceiptStatus>> {
    let ops: Vec<Vec<u8>> = store.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT cut_op FROM team_members WHERE state = 'cut' AND cut_op IS NOT NULL \
             GROUP BY cut_op ORDER BY MAX(cut_at) DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([RECEIPT_REMOVALS as i64], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })?;
    let mut out = Vec::new();
    for op in ops {
        let Ok(op) = <[u8; 32]>::try_from(op.as_slice()) else {
            continue;
        };
        let r = seen::receipts(store, &op)?;
        out.push(ReceiptStatus {
            removal: hex::encode(op),
            reported: r.reported,
            total: r.total,
            missing: r
                .missing
                .into_iter()
                .map(|(device, name, age)| MissingDevice {
                    device: device.to_string(),
                    name,
                    age,
                })
                .collect(),
        });
    }
    Ok(out)
}
