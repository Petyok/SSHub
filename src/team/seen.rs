//! Seen records (design 4.7, plan 3.4): a signed claim "these are the chain heads I hold", kept
//! newest per device in `team_seen`, gossiped through the Hub in `TeamSeen`, never part of the op
//! log. They exist for one reader: the admin who removed someone, who counts which devices have
//! reported the removal (containment of the cutting op in their heads). Nothing here refuses or
//! delays anyone.

use anyhow::{bail, Result};
use rusqlite::{params, OptionalExtension};
use sshub_sync_proto::limits::TIMESTAMP_SKEW_GRACE_SECS;
use sshub_sync_proto::team::{DomainId, TeamOp};

use crate::store::LauncherStore;
use crate::sync::crypto::{verify, DeviceIdentity};
use crate::sync::oplog::{DeviceId, Op, OpBody};
use crate::sync::protocol::{DeviceFormat, SeenHeadRef, SeenSink, WireSeen};
use crate::team::roster::{self, MemberState};

const TAG: &[u8] = b"sshub/team/seen/v1";
const MAX_HEADS: usize = 256;
/// A client uploads its own record at most this often per domain.
const OFFER_EVERY_SECS: i64 = 6 * 3600;
/// Under the 1 MiB frame limit with room for the frame itself.
const OFFER_BYTES_CAP: usize = 600_000;

fn is_hex16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The signed preimage: tag, then the compact canonical JSON of plan 3.4. `None` when an id is
/// not 16 lowercase hex (nothing honest produces one).
fn signed_bytes(
    domain: &DomainId,
    device: &str,
    counter: u64,
    ts: i64,
    heads: &[SeenHeadRef],
) -> Option<Vec<u8>> {
    if !is_hex16(device) || heads.len() > MAX_HEADS {
        return None;
    }
    let mut s = format!(
        "{{\"domain\":\"{}\",\"device\":\"{device}\",\"counter\":{counter},\"ts\":{ts},\"heads\":[",
        domain.hex()
    );
    for (i, h) in heads.iter().enumerate() {
        if !is_hex16(&h.device) || !is_hex16(&h.prefix) {
            return None;
        }
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"device\":\"{}\",\"seq\":{},\"prefix\":\"{}\"}}",
            h.device, h.seq, h.prefix
        ));
    }
    s.push_str("]}");
    let mut out = TAG.to_vec();
    out.extend_from_slice(s.as_bytes());
    Some(out)
}

pub fn sign_record(
    id: &DeviceIdentity,
    domain: &DomainId,
    counter: u64,
    ts: i64,
    heads: &[SeenHeadRef],
) -> WireSeen {
    let device = id.public().device_id();
    let sig = signed_bytes(domain, &device, counter, ts, heads)
        .map(|b| id.sign(&b))
        .unwrap_or([0u8; 64]);
    WireSeen {
        device,
        counter,
        ts,
        heads: heads.to_vec(),
        sig,
    }
}

pub fn verify_record(domain: &DomainId, device_ed25519: &[u8; 32], r: &WireSeen) -> bool {
    if crate::sync::crypto::device_id_of(device_ed25519) != r.device {
        return false;
    }
    match signed_bytes(domain, &r.device, r.counter, r.ts, &r.heads) {
        Some(b) => verify(device_ed25519, &b, &r.sig),
        None => false,
    }
}

struct Row {
    rec: WireSeen,
    received_at: i64,
}

fn load_row(store: &LauncherStore, device: &str) -> Result<Option<Row>> {
    #[allow(clippy::type_complexity)] // one row of `team_seen`, read once
    let raw: Option<(i64, i64, Vec<u8>, Vec<u8>, i64)> = store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT counter, ts, heads, sig, received_at FROM team_seen WHERE device_id = ?1",
            [device],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?)
    })?;
    Ok(raw.and_then(|(counter, ts, heads, sig, received_at)| {
        let heads: Vec<(String, u64, String)> = serde_json::from_slice(&heads).ok()?;
        Some(Row {
            rec: WireSeen {
                device: device.to_string(),
                counter: counter as u64,
                ts,
                heads: heads
                    .into_iter()
                    .map(|(device, seq, prefix)| SeenHeadRef {
                        device,
                        seq,
                        prefix,
                    })
                    .collect(),
                sig: sig.try_into().ok()?,
            },
            received_at,
        })
    }))
}

fn all_rows(store: &LauncherStore) -> Result<Vec<Row>> {
    let ids: Vec<String> = store.with_conn(|c| {
        let mut st = c.prepare("SELECT device_id FROM team_seen ORDER BY device_id")?;
        let rows = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows)
    })?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(r) = load_row(store, &id)? {
            out.push(r);
        }
    }
    Ok(out)
}

fn store_row(store: &LauncherStore, r: &WireSeen, now: i64) -> Result<()> {
    let heads: Vec<(&str, u64, &str)> = r
        .heads
        .iter()
        .map(|h| (h.device.as_str(), h.seq, h.prefix.as_str()))
        .collect();
    let heads = serde_json::to_vec(&heads)?;
    store.with_conn(|c| {
        c.execute(
            "INSERT OR REPLACE INTO team_seen (device_id, counter, ts, heads, sig, received_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![r.device, r.counter as i64, r.ts, heads, &r.sig[..], now],
        )?;
        Ok(())
    })
}

/// `last_seen_counter` of the cut that removed `device`, from the cutting op the roster holds.
fn cut_counter_limit(store: &LauncherStore, device: &str) -> Result<Option<u64>> {
    let op: Option<(Vec<u8>, Vec<u8>)> = store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT o.canonical, o.signature FROM team_members m JOIN sync_ops o ON o.op_hash = m.cut_op
             WHERE m.device_id = ?1 AND m.state = 'cut' ORDER BY m.from_seq DESC LIMIT 1",
            [device],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
    })?;
    let Some((canonical, sig)) = op else {
        return Ok(None);
    };
    let Ok(sig) = <[u8; 64]>::try_from(sig) else {
        return Ok(None);
    };
    let op = Op::from_canonical(&canonical, sig)?;
    Ok(limit_in_body(&op.body, device))
}

pub(crate) fn limit_in_body(body: &OpBody, device: &str) -> Option<u64> {
    match body {
        OpBody::Team(TeamOp::MemberRemove { cuts, .. })
        | OpBody::Team(TeamOp::ShareMemberRemove { cuts, .. }) => cuts
            .iter()
            .find(|c| c.device == device)
            .map(|c| c.last_seen_counter),
        _ => None,
    }
}

/// The shared acceptance of both sides: known device, valid signature, a counter above the stored
/// one (replays and counter resets are dropped), and for a cut device only up to the counter its
/// cut carries, and a `ts` no further ahead than the clock-skew grace every other timestamp of the
/// protocol gets (`TIMESTAMP_SKEW_GRACE_SECS`, as for ops and checkpoint proposals): a record dated
/// days ahead is not a clock that is a little off, it is a forged or broken one.
fn take_record(store: &LauncherStore, domain: &DomainId, r: &WireSeen, now: i64) -> Result<bool> {
    if r.counter > i64::MAX as u64 || r.ts > now.saturating_add(TIMESTAMP_SKEW_GRACE_SECS) {
        return Ok(false);
    }
    let dev: Option<(Vec<u8>, String)> = store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT ed25519, status FROM sync_devices WHERE device_id = ?1",
            [&r.device],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
    })?;
    let Some((key, status)) = dev else {
        return Ok(false);
    };
    let Ok(key) = <[u8; 32]>::try_from(key) else {
        return Ok(false);
    };
    if !verify_record(domain, &key, r) {
        return Ok(false);
    }
    match status.as_str() {
        "operational" => {}
        "revoked" => match cut_counter_limit(store, &r.device)? {
            Some(limit) if r.counter <= limit => {}
            _ => return Ok(false),
        },
        _ => return Ok(false),
    }
    if let Some(old) = load_row(store, &r.device)? {
        if r.counter <= old.rec.counter {
            return Ok(false);
        }
    }
    store_row(store, r, now)?;
    Ok(true)
}

pub struct HubSeenSink<'a> {
    store: &'a LauncherStore,
    domain: DomainId,
}

pub fn hub_sink<'a>(store: &'a LauncherStore, domain: DomainId) -> HubSeenSink<'a> {
    HubSeenSink { store, domain }
}

impl SeenSink for HubSeenSink<'_> {
    /// The records of all devices, as many as fit a frame.
    fn offer(&self) -> Vec<WireSeen> {
        let mut size = 0;
        let mut out = Vec::new();
        for row in all_rows(self.store).unwrap_or_default() {
            size += 260 + row.rec.heads.len() * 80;
            if size > OFFER_BYTES_CAP {
                break;
            }
            out.push(row.rec);
        }
        out
    }

    /// A device may submit only its own record.
    fn accept(&self, from: &DeviceId, records: Vec<WireSeen>) {
        for res in accept(self.store, self.domain, from, records) {
            if let Err(e) = res {
                eprintln!("sshub team-hub: seen record not stored: {e}");
            }
        }
    }

    /// The last format of every device that spoke to this Hub, for an active admin asking in a ROSTER
    /// round (the store of a roster round holds `team_device_format`; `formats_for` answers nothing for
    /// anyone else). Without this the Hub recorded the formats and never sent them.
    fn formats(&self, asker: &DeviceId) -> Vec<DeviceFormat> {
        formats_for(self.store, asker)
            .unwrap_or_default()
            .into_iter()
            .map(|(device, format, at)| DeviceFormat { device, format, at })
            .collect()
    }
}

/// The Hub's acceptance of seen records, shared by `HubSeenSink::accept` and the forger's
/// put-seen. One result per record, in order: `Ok` stored, `Err(why)` dropped (not from the
/// sender, unknown or non-member device, bad signature, replayed or reset counter, above a cut).
pub fn accept(
    store: &LauncherStore,
    domain: DomainId,
    from: &DeviceId,
    records: Vec<WireSeen>,
) -> Vec<Result<(), String>> {
    let now = crate::store::now_ts();
    records
        .iter()
        .map(|r| {
            if r.device != *from {
                return Err("not the sender's own record".to_string());
            }
            match take_record(store, &domain, r, now) {
                Ok(true) => Ok(()),
                Ok(false) => Err("record refused".to_string()),
                Err(e) => Err(format!("{e:#}")),
            }
        })
        .collect()
}

/// `(device, team_format, at)` of every device that spoke to the Hub, for `TeamSeen.formats`.
/// Empty unless `asker` is an active admin or owner of the roster: members never see it.
pub fn formats_for(roster_db: &LauncherStore, asker: &str) -> Result<Vec<(DeviceId, u16, i64)>> {
    let is_admin = roster::members(roster_db)?.iter().any(|m| {
        m.device == asker
            && m.state == MemberState::Active
            && matches!(
                m.role,
                sshub_sync_proto::team::Role::Owner | sshub_sync_proto::team::Role::Admin
            )
    });
    if !is_admin {
        return Ok(vec![]);
    }
    roster_db.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT device_id, team_format, at FROM team_device_format ORDER BY device_id",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)? as u16, r.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    })
}

pub struct ClientSeenSink<'a> {
    store: &'a LauncherStore,
    id: &'a DeviceIdentity,
    domain: DomainId,
    now: i64,
    /// A changed set of heads is reported at once instead of at most every `OFFER_EVERY_SECS`.
    immediate: bool,
}

pub fn client_sink<'a>(
    store: &'a LauncherStore,
    id: &'a DeviceIdentity,
    domain: DomainId,
    now: i64,
) -> ClientSeenSink<'a> {
    ClientSeenSink {
        store,
        id,
        domain,
        now,
        immediate: false,
    }
}

impl ClientSeenSink<'_> {
    /// For the roster: its ops are rare and an admin waits for the receipts of a removal, so a change
    /// is reported in the round after it, not up to six hours later. Spaces stay rate-limited.
    pub fn immediate(mut self) -> Self {
        self.immediate = true;
        self
    }
}

fn current_heads(store: &LauncherStore) -> Result<Vec<SeenHeadRef>> {
    store.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT device_id, seq, op_hash FROM sync_chain_heads ORDER BY device_id LIMIT 256",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|(device, seq, hash)| SeenHeadRef {
                device,
                seq: seq as u64,
                prefix: hex::encode(&hash[..8.min(hash.len())]),
            })
            .collect())
    })
}

impl ClientSeenSink<'_> {
    fn make_offer(&self) -> Result<Vec<WireSeen>> {
        let own = self.id.public().device_id();
        let heads = current_heads(self.store)?;
        if heads.is_empty() {
            return Ok(vec![]);
        }
        let prev = load_row(self.store, &own)?;
        if let Some(p) = &prev {
            let age = self.now - p.rec.ts;
            let throttled = !self.immediate && (0..OFFER_EVERY_SECS).contains(&age);
            if throttled || p.rec.heads == heads {
                return Ok(vec![]);
            }
        }
        // max(local, highest seen for this device) + 1: the Hub's echo of an older own record is
        // stored by `accept`, so it is part of `prev`.
        let counter = prev.map_or(0, |p| p.rec.counter) + 1;
        let rec = sign_record(self.id, &self.domain, counter, self.now, &heads);
        store_row(self.store, &rec, self.now)?;
        Ok(vec![rec])
    }
}

impl SeenSink for ClientSeenSink<'_> {
    fn offer(&self) -> Vec<WireSeen> {
        self.make_offer().unwrap_or_else(|e| {
            eprintln!("sshub: seen record not made: {e:#}");
            vec![]
        })
    }

    fn accept(&self, _from: &DeviceId, records: Vec<WireSeen>) {
        for r in &records {
            if let Err(e) = take_record(self.store, &self.domain, r, self.now) {
                eprintln!("sshub: seen record not stored: {e:#}");
            }
        }
    }
}

pub struct Receipts {
    pub reported: u32,
    pub total: u32,
    /// (device, name, age in seconds)
    pub missing: Vec<(DeviceId, String, i64)>,
}

pub fn receipts(roster: &LauncherStore, removal_op: &[u8; 32]) -> Result<Receipts> {
    receipts_at(roster, removal_op, crate::store::now_ts())
}

/// A device has reported the removal when its record has a head of the cutting admin at or above
/// the cutting op that matches the op the roster holds at that seq (containment: void ops are
/// stored, so this holds above a cut too). The total is every other active, non-recovery device.
pub(crate) fn receipts_at(
    roster: &LauncherStore,
    removal_op: &[u8; 32],
    now: i64,
) -> Result<Receipts> {
    let found: Option<(String, i64, i64)> = roster.with_conn(|c| {
        Ok(c.query_row(
            "SELECT device_id, seq, timestamp FROM sync_ops WHERE op_hash = ?1",
            [&removal_op[..]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
    })?;
    let Some((author, seq, removed_at)) = found else {
        bail!("the removal is not in this roster");
    };
    let seq = seq as u64;
    let mut reported = 0;
    let mut total = 0;
    let mut missing = Vec::new();
    for m in roster::members(roster)? {
        if m.state != MemberState::Active || m.is_recovery || m.device == author {
            continue;
        }
        total += 1;
        let row = load_row(roster, &m.device)?;
        let contained = match &row {
            Some(r) => contains(roster, &r.rec, &author, seq, removal_op)?,
            None => false,
        };
        if contained {
            reported += 1;
            continue;
        }
        // The age counts from the record's time, unless that is in the future (then from when it
        // arrived); a device that never reported counts from the removal itself.
        let since = match &row {
            Some(r) if r.rec.ts > now + TIMESTAMP_SKEW_GRACE_SECS => r.received_at,
            Some(r) => r.rec.ts.min(r.received_at),
            None => removed_at,
        };
        missing.push((m.device.clone(), m.name.clone(), (now - since).max(0)));
    }
    missing.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    Ok(Receipts {
        reported,
        total,
        missing,
    })
}

fn contains(
    roster: &LauncherStore,
    rec: &WireSeen,
    author: &str,
    seq: u64,
    removal_op: &[u8; 32],
) -> Result<bool> {
    for h in rec
        .heads
        .iter()
        .filter(|h| h.device == author && h.seq >= seq)
    {
        let held: Option<Vec<u8>> = roster.with_conn(|c| {
            Ok(c.query_row(
                "SELECT op_hash FROM sync_ops WHERE device_id = ?1 AND seq = ?2",
                params![author, h.seq as i64],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        let Some(held) = held else { continue };
        let prefix_ok = held.len() >= 8 && hex::encode(&held[..8]) == h.prefix;
        if prefix_ok && (h.seq != seq || held[..] == removal_op[..]) {
            return Ok(true);
        }
    }
    Ok(false)
}
