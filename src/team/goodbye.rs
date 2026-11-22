//! The goodbye door (design 6): a device cut in the last 90 days keeps one authorized-keys line
//! whose command prints a pre-rendered stub. `main_goodbye` never opens SQLite; the single
//! renderer writes the stubs. A stub holds two fixed line templates and nothing else, never a key
//! rotation (it would carry other members' grants).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::team::authkeys::{hub_dir, write_atomic, GOODBYE_WINDOW_SECS};
use crate::team::roster::{self, CutRow};

/// Longest name drawn in a stub.
const NAME_CHARS: usize = 64;

fn is_hex16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Control characters, bidi controls and the characters that frame a field never reach a stub.
pub(crate) fn clean_name(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '"' | '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
        })
        .take(NAME_CHARS)
        .collect()
}

/// Line 1: who, by whom, when, which team. Line 2: the chain link a member's client checks.
pub fn stub_text(cut: &CutRow) -> String {
    format!(
        "sshub-goodbye v1 device={} by={} at={} team=\"{}\" admin=\"{}\"\nlink={}\n",
        cut.device,
        cut.by,
        cut.at,
        clean_name(&cut.team_name),
        clean_name(&cut.by_name),
        hex::encode(&cut.chain_link)
    )
}

pub(crate) fn stub_path(paths: &ProfilePaths, device: &str) -> Result<PathBuf> {
    anyhow::ensure!(is_hex16(device), "not a device id");
    Ok(hub_dir(paths).join("goodbye").join(format!("{device}.txt")))
}

pub fn write_stub(paths: &ProfilePaths, cut: &CutRow) -> Result<()> {
    let path = stub_path(paths, &cut.device)?;
    fs::create_dir_all(path.parent().expect("has a parent")).context("create goodbye dir")?;
    write_atomic(&path, stub_text(cut).as_bytes(), 0o644)
}

/// Writes the stub of every cut in `cuts` and deletes stubs of devices that left the window.
pub(crate) fn render_set(paths: &ProfilePaths, cuts: &[CutRow]) -> Result<()> {
    for cut in cuts {
        if is_hex16(&cut.device) {
            write_stub(paths, cut)?;
        }
    }
    let dir = hub_dir(paths).join("goodbye");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".txt") else {
            continue;
        };
        if is_hex16(id) && !cuts.iter().any(|c| c.device == id) {
            let _ = fs::remove_file(e.path());
        }
    }
    Ok(())
}

pub fn render_all(paths: &ProfilePaths, roster: &LauncherStore, now: i64) -> Result<()> {
    render_set(paths, &goodbye_rows(roster, now)?)
}

/// Everyone who gets a goodbye line: the devices cut in the window, and those whose admission a cut voided.
pub(crate) fn goodbye_rows(roster: &LauncherStore, now: i64) -> Result<Vec<CutRow>> {
    let mut rows = roster::cut_recently(roster, now, GOODBYE_WINDOW_SECS)?;
    rows.extend(voided_admissions(roster, now, GOODBYE_WINDOW_SECS)?);
    // A device cut only by a recovery device keeps its MEMBER line (see `vetoable_devices`), no goodbye.
    let vetoable: Vec<String> = vetoable_devices(roster, now)?
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    rows.retain(|c| !vetoable.contains(&c.device));
    Ok(rows)
}

/// Devices cut only by a recovery device (design 4.3 3b): sshd must still let them in, because the one thing
/// they may do is push a `RecoveryReject` to the roster (the Hub takes nothing else from them). Once the
/// veto settles they are live again and this list no longer holds them.
pub(crate) fn vetoable_devices(
    roster: &LauncherStore,
    now: i64,
) -> Result<Vec<(String, [u8; 32])>> {
    let mut out = Vec::new();
    for c in roster::cut_recently(roster, now, GOODBYE_WINDOW_SECS)? {
        if crate::team::recovery::cut_only_by_recovery(roster, &c.device)? {
            out.push((c.device, c.ed25519));
        }
    }
    Ok(out)
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let at = line.find(&format!("{key}="))? + key.len() + 1;
    let rest = &line[at..];
    if let Some(q) = rest.strip_prefix('"') {
        q.split('"').next()
    } else {
        rest.split(' ').next()
    }
}

/// The device a stub names (`device=` of its first line).
pub fn stub_device(stub: &str) -> Option<String> {
    field(stub.lines().next()?, "device").map(str::to_string)
}

/// Client side: a stub counts only if it is PROVEN. Line 2 carries the cutting op itself (canonical
/// bytes and signature, `CutRow::chain_link`), so a device that was cut while it was away, and never held
/// the cut, can still check it with what it does hold: the op is signed by a device the roster it holds
/// knows as an active admin or owner, and its body cuts the named device. Or the roster it holds already
/// records the same cut. A malicious Hub cannot render a stub for a live member: it cannot sign for an
/// admin. Anything but the two exact lines fails.
pub fn verify_stub(stub: &str, roster: &LauncherStore) -> bool {
    let lines: Vec<&str> = stub.lines().collect();
    let [l1, l2] = lines[..] else {
        return false;
    };
    if !l1.starts_with("sshub-goodbye v1 ") || !l2.starts_with("link=") {
        return false;
    }
    let (Some(device), Some(by), Some(at), Some(team), Some(admin)) = (
        field(l1, "device"),
        field(l1, "by"),
        field(l1, "at").and_then(|v| v.parse::<i64>().ok()),
        field(l1, "team"),
        field(l1, "admin"),
    ) else {
        return false;
    };
    let Ok(link) = hex::decode(&l2["link=".len()..]) else {
        return false;
    };
    if proves_cut(roster, device, by, &link) || proves_voided_admission(roster, device, by, &link) {
        return true;
    }
    // Ten years back is more than any window; `at` is the cut time itself.
    let Ok(cuts) = roster::cut_recently(roster, crate::store::now_ts(), 10 * 365 * 86_400) else {
        return false;
    };
    cuts.iter().any(|c| {
        c.device == device
            && c.by == by
            && c.at == at
            && c.chain_link == link
            && clean_name(&c.team_name) == team
            && clean_name(&c.by_name) == admin
    })
}

/// `link` is a signed op (canonical bytes, then the 64-byte signature) by `by`, an active admin or owner of
/// `roster`, and a `MemberRemove`: returns its cuts.
fn signed_cuts(
    roster: &LauncherStore,
    by: &str,
    link: &[u8],
) -> Option<Vec<sshub_sync_proto::team::Cut>> {
    use sshub_sync_proto::team::{Role, TeamOp};

    use crate::sync::oplog::{Op, OpBody};
    let split = link.len().checked_sub(64)?;
    let (canonical, sig) = link.split_at(split);
    let sig = <[u8; 64]>::try_from(sig).ok()?;
    let op = Op::from_canonical(canonical, sig).ok()?;
    if op.device_id != by
        || !matches!(
            roster::role_of(roster, &by.to_string()),
            Ok(Some(Role::Admin | Role::Owner))
        )
    {
        return None;
    }
    let key: Option<Vec<u8>> = roster
        .with_conn(|c| {
            use rusqlite::OptionalExtension;
            Ok(c.query_row(
                "SELECT ed25519 FROM sync_devices WHERE device_id = ?1",
                [by],
                |r| r.get(0),
            )
            .optional()?)
        })
        .ok()
        .flatten();
    let key = <[u8; 32]>::try_from(key?).ok()?;
    if !op.verify(&key) {
        return None;
    }
    match op.body {
        OpBody::Team(TeamOp::MemberRemove { cuts, .. }) => Some(cuts),
        _ => None,
    }
}

/// The signed op names `device` in one of its cuts.
fn proves_cut(roster: &LauncherStore, device: &str, by: &str, link: &[u8]) -> bool {
    signed_cuts(roster, by, link).is_some_and(|cuts| cuts.iter().any(|c| c.device == device))
}

/// The signed op cuts the admin who ADMITTED `device`, and the roster this device holds shows that
/// admission (an op of that admin) above the cut's `last_seq`: the admission is void, and with it the
/// device's place in the team (design 4.4 cascade), without anyone ever cutting the device itself.
fn proves_voided_admission(roster: &LauncherStore, device: &str, by: &str, link: &[u8]) -> bool {
    use sshub_sync_proto::team::TeamOp;

    use crate::sync::oplog::{Op, OpBody};
    let Some(cuts) = signed_cuts(roster, by, link) else {
        return false;
    };
    admissions_of(roster, device).into_iter().any(|op: Op| {
        matches!(
            &op.body,
            OpBody::Team(TeamOp::MemberAdd { .. } | TeamOp::MemberDeviceAdd { .. })
        ) && cuts
            .iter()
            .any(|c| c.device == op.device_id && op.seq > c.last_seq)
    })
}

/// Every stored op of `roster` that admits `device` (a `MemberAdd` or `MemberDeviceAdd` naming its key).
fn admissions_of(roster: &LauncherStore, device: &str) -> Vec<crate::sync::oplog::Op> {
    use sshub_sync_proto::team::TeamOp;

    use crate::sync::oplog::{Op, OpBody};
    let rows: Vec<(Vec<u8>, Vec<u8>)> = roster
        .with_conn(|c| {
            let mut st = c.prepare(
                "SELECT canonical, signature FROM sync_ops WHERE kind IN ('MemberAdd', 'MemberDeviceAdd')",
            )?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(canonical, sig)| {
            let op = Op::from_canonical(&canonical, <[u8; 64]>::try_from(sig).ok()?).ok()?;
            let named = match &op.body {
                OpBody::Team(TeamOp::MemberAdd { device: d, .. })
                | OpBody::Team(TeamOp::MemberDeviceAdd { device: d, .. }) => d.device_id(),
                _ => return None,
            };
            (named == device).then_some(op)
        })
        .collect()
}

/// Devices whose admission was voided because the admin that made it was cut, with that admin's cut as the
/// proof (`CutRow::chain_link`): they never held a place the cut removed, so `cut_recently` does not list
/// them, yet their key must reach the goodbye door, not a refusal that looks like an outage.
pub fn voided_admissions(
    roster: &LauncherStore,
    now: i64,
    within_secs: i64,
) -> Result<Vec<CutRow>> {
    use sshub_sync_proto::team::TeamOp;

    use crate::sync::oplog::{Op, OpBody};
    let cuts_by_admin = roster::cut_recently(roster, now, within_secs)?;
    let rows: Vec<(Vec<u8>, Vec<u8>)> = roster.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT canonical, signature FROM sync_ops
             WHERE kind IN ('MemberAdd', 'MemberDeviceAdd') AND state = 'void' AND reason LIKE '%cut%'",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    let live: Vec<String> = roster::live_devices(roster)?
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    let mut out: Vec<CutRow> = Vec::new();
    for (canonical, sig) in rows {
        let Ok(sig) = <[u8; 64]>::try_from(sig) else {
            continue;
        };
        let Ok(op) = Op::from_canonical(&canonical, sig) else {
            continue;
        };
        let device = match &op.body {
            OpBody::Team(TeamOp::MemberAdd { device, .. })
            | OpBody::Team(TeamOp::MemberDeviceAdd { device, .. }) => device,
            _ => continue,
        };
        let id = device.device_id();
        if live.contains(&id) || out.iter().any(|c| c.device == id) {
            continue;
        }
        // the cut of the admitting admin (`op.device_id`), recent enough to still be shown
        let Some(cut) = cuts_by_admin.iter().find(|c| c.device == op.device_id) else {
            continue;
        };
        out.push(CutRow {
            device: id,
            ed25519: device.ed25519_pub,
            by: cut.by.clone(),
            by_name: cut.by_name.clone(),
            at: cut.at,
            team_name: cut.team_name.clone(),
            chain_link: cut.chain_link.clone(),
        });
    }
    Ok(out)
}
