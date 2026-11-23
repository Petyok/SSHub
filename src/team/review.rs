//! Review of foreign content in a team space (design 5.2): tier A applies at once, tier B (the fields that can
//! run code, forward keys, relay traffic or re-point a pin) is held per device and approved in groups by value.
//! `tier_of` is a pure function of the op and the stored pins: arrival order is not an input.
//!
//! Stage 1 scope of this file (plan A5, built by lane A until the review builder's branch merges): the tier
//! function over the dangerous tuple, grouping by value, the per-author cap line, approve and reject.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use rusqlite::Connection;
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody, OpTier};
use sshub_sync_proto::team::TeamOp;

use crate::store::LauncherStore;

/// More than this many held items from one author collapse into one cap line.
pub const CAP_LINE_AFTER: usize = 20;

fn text(v: &Option<Option<String>>, skip: &str) -> Option<String> {
    match v {
        Some(Some(s)) if !s.trim().is_empty() && s != skip => Some(s.clone()),
        _ => None,
    }
}

/// The effective-tuple fields this op sets to a non-empty value (`forward_agent, remote_command, environment,
/// transport, proxy_jump` of a host; the three defaults of a group), as `(field, value)`. Clearing a field or
/// setting the empty tuple (`false`, `ssh`, nothing) never prompts.
fn tuple_changes(body: &OpBody) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match body {
        OpBody::HostUpsert { fields: f, .. } => {
            if f.forward_agent == Some(Some(true)) {
                out.push(("forward_agent".to_string(), "true".to_string()));
            }
            for (k, v) in [
                ("remote_command", text(&f.remote_command, "")),
                ("environment", text(&f.environment, "")),
                ("transport", text(&f.transport, "ssh")),
                ("proxy_jump", text(&f.proxy_jump, "")),
            ] {
                if let Some(v) = v {
                    out.push((k.to_string(), v));
                }
            }
        }
        OpBody::GroupUpsert { fields: f, .. } => {
            if f.default_forward_agent == Some(Some(true)) {
                out.push(("default_forward_agent".to_string(), "true".to_string()));
            }
            for (k, v) in [
                ("default_proxy_jump", text(&f.default_proxy_jump, "")),
                ("default_transport", text(&f.default_transport, "ssh")),
            ] {
                if let Some(v) = v {
                    out.push((k.to_string(), v));
                }
            }
        }
        _ => {}
    }
    out
}

/// A pin is tier A only when it is the host creator's own pin and no pin op of that host disagrees with it;
/// a pin by anyone else, or one that changes or contradicts another pin, is tier B. Computed from the pin ops
/// alone, so arrival order is not an input (a pin that arrives before its host is judged like one after it).
fn pin_tier(conn: &Connection, op: &Op, host_uid: &[u8; 16], fp: &[u8; 32]) -> Result<OpTier> {
    if !sshub_sync_proto::team::ids::uid_tag_matches(host_uid, &op.device_id) {
        return Ok(OpTier::Yellow);
    }
    let mut s = conn.prepare("SELECT canonical, signature FROM sync_ops WHERE kind = 'HostPin'")?;
    let rows = s.query_map([], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (c, sg) = row?;
        let sig: [u8; 64] = sg
            .try_into()
            .map_err(|_| anyhow::anyhow!("signature length"))?;
        if let OpBody::Team(TeamOp::HostPin { host_uid: u, fp: f }) =
            Op::from_canonical(&c, sig)?.body
        {
            if &u == host_uid && &f != fp {
                return Ok(OpTier::Yellow);
            }
        }
    }
    Ok(OpTier::Green)
}

/// The hop values (`proxy_jump`, `default_proxy_jump`) a person approved in this domain: "approved hops are
/// remembered; later hosts using the same hop apply at once" (design 5.2). Read from the approved ops, so it is a
/// function of the ops and the human decisions, never of arrival order. Other tuple fields are per host: a new
/// host with an already approved `remote_command` is still held (design 5.2, "holds each newcomer's changed
/// tuple").
fn approved_hops(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut s = conn.prepare(
        "SELECT canonical, signature FROM sync_ops WHERE state = 'approved' AND kind IN ('HostUpsert','GroupUpsert')",
    )?;
    let rows = s
        .query_map([], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (c, sg) in rows {
        let sig: [u8; 64] = sg
            .try_into()
            .map_err(|_| anyhow::anyhow!("signature length"))?;
        let op = Op::from_canonical(&c, sig)?;
        out.extend(
            tuple_changes(&op.body)
                .into_iter()
                .filter(|(k, _)| is_hop(k)),
        );
    }
    Ok(out)
}

fn is_hop(field: &str) -> bool {
    matches!(field, "proxy_jump" | "default_proxy_jump")
}

/// A: applies at once (`Green`). B: held on this device (`Yellow`).
pub(crate) fn tier_of(conn: &Connection, op: &Op) -> Result<OpTier> {
    if let OpBody::Team(TeamOp::HostPin { host_uid, fp }) = &op.body {
        return pin_tier(conn, op, host_uid, fp);
    }
    let changes = tuple_changes(&op.body);
    if changes.is_empty() {
        return Ok(OpTier::Green);
    }
    // only hop changes can be known; any other tuple field holds the op
    if changes.iter().all(|(k, _)| is_hop(k)) {
        let known = approved_hops(conn)?;
        if changes.iter().all(|c| known.contains(c)) {
            return Ok(OpTier::Green);
        }
    }
    Ok(OpTier::Yellow)
}

#[derive(Clone, Debug)]
pub struct ReviewGroup {
    pub id: String,
    pub summary: String,
    pub ops: Vec<[u8; 32]>,
    pub author: DeviceId,
    pub paged: bool,
}

fn pending_ops(conn: &Connection) -> Result<Vec<(Op, [u8; 32])>> {
    let mut s = conn.prepare(
        "SELECT op_hash, canonical, signature FROM sync_ops WHERE state = 'pending' AND reason = 'tier' ORDER BY op_hash",
    )?;
    let rows = s.query_map([], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (h, c, s) = row?;
        let sig: [u8; 64] = s
            .try_into()
            .map_err(|_| anyhow::anyhow!("signature length"))?;
        out.push((
            Op::from_canonical(&c, sig)?,
            h.try_into().map_err(|_| anyhow::anyhow!("hash length"))?,
        ));
    }
    Ok(out)
}

fn group_id(author: &DeviceId, changes: &[(String, String)]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(author.as_bytes());
    for (k, v) in changes {
        h.update(k.as_bytes());
        h.update(v.as_bytes());
    }
    hex::encode(&h.finalize().as_bytes()[..8])
}

/// Held items grouped by (author, changed value). An author with more than [`CAP_LINE_AFTER`] items shows as
/// ONE paged line that can be rejected or opened, never approved as one line.
pub fn groups(store: &LauncherStore) -> Result<Vec<ReviewGroup>> {
    store.with_conn(|conn| {
        let mut by: BTreeMap<(DeviceId, String), ReviewGroup> = BTreeMap::new();
        let mut per_author: BTreeMap<DeviceId, usize> = BTreeMap::new();
        let ops = pending_ops(conn)?;
        for (op, _) in &ops {
            *per_author.entry(op.device_id.clone()).or_default() += 1;
        }
        for (op, hash) in ops {
            let author = op.device_id.clone();
            let paged = per_author[&author] > CAP_LINE_AFTER;
            let (id, summary) = if paged {
                (
                    format!("author-{author}"),
                    format!("{} changes from {} waiting", per_author[&author], author),
                )
            } else {
                let mut ch = tuple_changes(&op.body);
                if ch.is_empty() {
                    ch.push(("pin".into(), format!("{:?}", op.body)));
                }
                (
                    group_id(&author, &ch),
                    ch.iter()
                        .map(|(k, v)| format!("{k} = {v}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            };
            let g = by
                .entry((author.clone(), id.clone()))
                .or_insert(ReviewGroup {
                    id,
                    summary,
                    ops: Vec::new(),
                    author,
                    paged,
                });
            g.ops.push(hash);
        }
        Ok(by.into_values().collect())
    })
}

fn resolve(store: &LauncherStore, id: &str, approve: bool) -> Result<usize> {
    let gs = groups(store)?;
    let Some(g) = gs.iter().find(|g| g.id == id) else {
        bail!("no such review group");
    };
    if approve && g.paged {
        bail!("a paged line cannot be approved as one line");
    }
    // The shared path (`pending::resolve`): state, team settle and the re-projection of the entity, so an
    // approved field reaches the hosts table. Approving the first op of a group makes its hop known, so the
    // settle releases the rest of the group (and the same hop from anyone else) at once: those are skipped, and
    // the count is every op of the group that no longer waits.
    for h in &g.ops {
        if store.sync_pending_reason(h)?.as_deref() == Some("tier") {
            store.sync_resolve_pending(h, approve)?;
        }
    }
    let mut n = 0;
    for h in &g.ops {
        if store.sync_pending_reason(h)?.is_none() {
            n += 1;
        }
    }
    Ok(n)
}

/// Sets Approved on the rows of one group, then settles.
pub fn approve_group(store: &LauncherStore, id: &str) -> Result<usize> {
    resolve(store, id, true)
}

pub fn reject_group(store: &LauncherStore, id: &str) -> Result<usize> {
    resolve(store, id, false)
}
