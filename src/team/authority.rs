//! The team authority function (SSHub #81 stage 1, plan 3.3, design 4.3): the state of every op of one team
//! domain, a pure function of the SET of ops in that domain. It never reads lamport, a timestamp, the arrival
//! order, an op's stored state (except a human's Approved or Rejected, applied last) or a clock. The one
//! non-op input is fork evidence (`team_forks`, a local table), stated in the contract.
//!
//! `settle` recomputes every row and rebuilds the derived tables; `settle_incremental` is the same function
//! restricted to a chunk of plain host and identity content where it provably gives the same answer
//! (`can_settle_incrementally`).
//!
//! Algorithm: the authority ops are judged by simultaneous rounds from "nothing is valid": round `r` builds
//! the model of the ops valid in round `r - 1` (`model.rs`) and judges every authority op against it
//! (`eval.rs`) until the valid set stops changing. A round is a pure function of the previous one, so no
//! iteration order matters. Content ops are judged once against the final model.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody, OpTier};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::{uid_hex, Uid};

use crate::sync::domain_gate::{self, DomainKind};
use crate::sync::oplog::merge::State;

mod eval;
pub(crate) mod model;

use eval::Ev;
use model::{build, Ctx, Hash, Model};

/// The authority state of one op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthState {
    Applied,
    Void(&'static str),
    /// The op a rule needs (a basis, a cut's head, an invite) has not arrived.
    Held {
        missing: [u8; 32],
    },
}

/// What the authority function may know about an op: the op and its hash, no state, reason or local flag.
pub struct OpView<'a> {
    pub op: &'a Op,
    pub hash: [u8; 32],
}

/// A change of one row's stored state, for `merge::team_transition` to write.
#[derive(Clone, Debug)]
pub struct Transition {
    pub op: [u8; 32],
    pub(crate) to: State,
    pub reason: Option<String>,
}

/// More rounds than any honest log needs (the longest chain of grants plus cuts); a log that has not settled
/// by then keeps the ops valid in all of the last three rounds, which is still a function of the set.
const MAX_ROUNDS: usize = 256;

/// The valid set, its model, and, when two concurrent ops swing each other (period 2), the union of the two
/// sets: an op that is void only because of the swing is told its reason from that union.
fn fixpoint(ctx: &Ctx) -> (HashSet<Hash>, Model, Option<HashSet<Hash>>) {
    let auth: Vec<usize> = (0..ctx.recs.len())
        .filter(|&i| model::is_authority(&ctx.recs[i]))
        .collect();
    let mut valid: HashSet<Hash> = HashSet::new();
    let mut history: Vec<HashSet<Hash>> = Vec::new();
    for _ in 0..MAX_ROUNDS {
        let m = build(ctx, &valid);
        let ev = Ev::new(ctx, &m, &valid, HashSet::new());
        let next: HashSet<Hash> = auth
            .iter()
            .map(|&i| &ctx.recs[i])
            .filter(|r| matches!(ev.verdict(r), AuthState::Applied))
            .map(|r| r.hash)
            .collect();
        if next == valid {
            return (valid, m, None);
        }
        // a period-2 swing (two concurrent ops that each void the other): both stay void
        if history.len() >= 2 && next == history[history.len() - 1] {
            let stable: HashSet<Hash> = valid.intersection(&next).copied().collect();
            let loose: HashSet<Hash> = valid.union(&next).copied().collect();
            let m = build(ctx, &stable);
            return (stable, m, Some(loose));
        }
        history.push(valid);
        valid = next;
    }
    // no fixpoint: intersect the last three rounds
    let n = history.len();
    let last: Vec<&HashSet<Hash>> = history[n.saturating_sub(2)..]
        .iter()
        .chain(Some(&valid))
        .collect();
    let stable: HashSet<Hash> = valid
        .iter()
        .filter(|h| last.iter().all(|s| s.contains(*h)))
        .copied()
        .collect();
    let m = build(ctx, &stable);
    (stable, m, None)
}

/// The rows of a settle: what each op ends as.
pub(crate) struct Outcome {
    pub state: State,
    pub reason: Option<String>,
    pub held: Option<Hash>,
}

fn final_outcome(
    conn: &Connection,
    ev: &Ev<'_>,
    loose: Option<&Ev<'_>>,
    valid: &HashSet<Hash>,
    r: &model::Rec,
) -> Result<Outcome> {
    let void = |c: &str| Outcome {
        state: State::Void,
        reason: Some(format!("team-void:{c}")),
        held: None,
    };
    let mut verdict = ev.verdict(r);
    // an authority op that the rounds settled as not valid is void even when judged alone against the final
    // model says otherwise (two concurrent ops that each void the other)
    if model::is_authority(r) && verdict == AuthState::Applied && !valid.contains(&r.hash) {
        verdict = match loose.map(|l| l.verdict(r)) {
            Some(AuthState::Void(c)) => AuthState::Void(c),
            _ => AuthState::Void("conflict"),
        };
    }
    Ok(match verdict {
        AuthState::Void(c) => void(c),
        AuthState::Held { missing } => Outcome {
            state: State::Pending,
            reason: Some("team-held".into()),
            held: Some(missing),
        },
        AuthState::Applied => {
            // a human's decision outranks the computed state, never a void
            if matches!(r.state, State::Approved | State::Rejected) {
                Outcome {
                    state: r.state,
                    reason: r.reason.clone(),
                    held: None,
                }
            } else if model::is_authority(r) {
                Outcome {
                    state: State::Applied,
                    reason: None,
                    held: None,
                }
            } else {
                match crate::team::review::tier_of(conn, &r.op)? {
                    OpTier::Green => Outcome {
                        state: State::Applied,
                        reason: None,
                        held: None,
                    },
                    _ => Outcome {
                        state: State::Pending,
                        reason: Some("tier".into()),
                        held: None,
                    },
                }
            }
        }
    })
}

fn changed(r: &model::Rec, o: &Outcome) -> bool {
    r.state != o.state || r.reason != o.reason
}

/// Recompute the state of every row of the domain from the op set; rebuild the derived tables and the
/// `sync_devices` projection (the last-seen times are kept). Returns only the rows whose state changes.
pub(crate) fn settle(
    conn: &Connection,
    kind: DomainKind,
    domain: DomainId,
) -> Result<Vec<Transition>> {
    let ctx = Ctx::load(conn, kind, domain, None)?;
    let (valid, m, loose) = fixpoint(&ctx);
    let loose_m = loose.as_ref().map(|u| build(&ctx, u));
    let loose_ev = loose
        .as_ref()
        .zip(loose_m.as_ref())
        .map(|(u, m2)| Ev::new(&ctx, m2, u, HashSet::new()));
    let ev = Ev::new(&ctx, &m, &valid, Ev::created_in(&ctx));
    let mut outs: Vec<Outcome> = Vec::with_capacity(ctx.recs.len());
    let mut ts = Vec::new();
    for r in &ctx.recs {
        let o = final_outcome(conn, &ev, loose_ev.as_ref(), &valid, r)?;
        if changed(r, &o) {
            ts.push(Transition {
                op: r.hash,
                to: o.state,
                reason: o.reason.clone(),
            });
        }
        outs.push(o);
    }
    crate::team::effects::rebuild(conn, &ctx, &m, &outs)?;
    crate::team::effects::set_forks_seen(conn)?;
    Ok(ts)
}

/// `settle` restricted to `new_ops`, which must satisfy `can_settle_incrementally`. Tables are untouched: a
/// content-only chunk changes no derived table.
pub(crate) fn settle_incremental(
    conn: &Connection,
    kind: DomainKind,
    domain: DomainId,
    new_ops: &[[u8; 32]],
) -> Result<Vec<Transition>> {
    let ctx = Ctx::load(conn, kind, domain, Some(new_ops))?;
    let (valid, m, loose) = fixpoint(&ctx);
    let loose_m = loose.as_ref().map(|u| build(&ctx, u));
    let loose_ev = loose
        .as_ref()
        .zip(loose_m.as_ref())
        .map(|(u, m2)| Ev::new(&ctx, m2, u, HashSet::new()));
    let mut created = Ev::created_in(&ctx);
    for r in &ctx.recs {
        if let Some(uid) = eval::upsert_uid(&r.op.body) {
            for (d, s) in creators_in_db(conn, &uid)? {
                if sshub_sync_proto::team::ids::uid_derives_from(&uid, &d, s) {
                    created.insert(uid);
                }
            }
        }
    }
    let ev = Ev::new(&ctx, &m, &valid, created);
    let wanted: HashSet<Hash> = new_ops.iter().copied().collect();
    let mut ts = Vec::new();
    for r in ctx.recs.iter().filter(|r| wanted.contains(&r.hash)) {
        let o = final_outcome(conn, &ev, loose_ev.as_ref(), &valid, r)?;
        if changed(r, &o) {
            ts.push(Transition {
                op: r.hash,
                to: o.state,
                reason: o.reason,
            });
        }
    }
    Ok(ts)
}

/// Stored ops that wrote this uid (`sync_ops.subject` is the uid hex).
fn creators_in_db(conn: &Connection, uid: &Uid) -> Result<Vec<(String, u64)>> {
    let mut s = conn.prepare_cached("SELECT device_id, seq FROM sync_ops WHERE subject = ?1")?;
    let rows = s.query_map([uid_hex(uid)], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (d, s) = r?;
        out.push((d, s.max(0) as u64));
    }
    Ok(out)
}

/// Whether `settle_incremental` gives the answer of `settle` for this chunk (plan 3.3). Any failed clause
/// takes the full settle.
pub(crate) fn can_settle_incrementally(conn: &Connection, new_ops: &[[u8; 32]]) -> Result<bool> {
    let mut uids: Vec<Uid> = Vec::new();
    let mut names: Vec<(Uid, String)> = Vec::new();
    for h in new_ops {
        let row: Option<(Vec<u8>, Vec<u8>)> = conn
            .query_row(
                "SELECT canonical, signature FROM sync_ops WHERE op_hash = ?1",
                [&h[..]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((canonical, sig)) = row else {
            return Ok(false);
        };
        let sig: [u8; 64] = match sig.try_into() {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        let op = Op::from_canonical(&canonical, sig)?;
        // (1) plain host and identity content only
        match &op.body {
            OpBody::HostUpsert { host_uid, fields } => {
                // a group, a hop or a new name could change another row's effective tuple
                if fields.group_uids.is_some() || fields.proxy_jump.is_some() {
                    return Ok(false);
                }
                uids.push(*host_uid);
                if let Some(n) = &fields.name {
                    names.push((*host_uid, n.clone()));
                }
            }
            OpBody::HostDelete { host_uid } => uids.push(*host_uid),
            OpBody::IdentityUpsert { identity_uid, .. }
            | OpBody::IdentityDelete { identity_uid } => uids.push(*identity_uid),
            _ => return Ok(false),
        }
    }
    // (2) the touched uids are no hop of another host and no group default hop
    let mut hops: HashSet<String> = HashSet::new();
    {
        let mut s = conn.prepare(
            "SELECT canonical FROM sync_ops WHERE kind IN ('HostUpsert','GroupUpsert') AND instr(canonical, X'23') > 0",
        )?;
        for row in s.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            let bytes = row?;
            let text = String::from_utf8_lossy(&bytes);
            for part in text.split('#').skip(1) {
                let tok: String = part.chars().take(32).collect();
                if tok.len() == 32 {
                    hops.insert(tok);
                }
            }
        }
    }
    if uids.iter().any(|u| hops.contains(&uid_hex(u))) {
        return Ok(false);
    }
    // the touched hosts are in no group: a group member's tuple depends on the group's defaults
    // (a host op with group_uids already failed (1); an older op of the same uid may still have set them)
    {
        let mut s = conn.prepare("SELECT 1 FROM sync_ops WHERE kind = 'GroupUpsert' LIMIT 1")?;
        if s.exists([])? {
            // groups exist in this domain: only hosts that were never in a group qualify; the conservative
            // check is "no stored host op of these uids names group_uids"
            for u in &uids {
                let mut q = conn.prepare_cached(
                    "SELECT canonical FROM sync_ops WHERE subject = ?1 AND kind = 'HostUpsert'",
                )?;
                for row in q.query_map([uid_hex(u)], |r| r.get::<_, Vec<u8>>(0))? {
                    if String::from_utf8_lossy(&row?).contains("\"group_uids\"") {
                        return Ok(false);
                    }
                }
            }
        }
    }
    // a name that another uid already carries resolves to nothing for every holder
    if !names.is_empty() {
        let mut live: HashMap<String, Vec<String>> = HashMap::new();
        let mut s =
            conn.prepare("SELECT subject, canonical FROM sync_ops WHERE kind = 'HostUpsert'")?;
        for row in s.query_map([], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Vec<u8>>(1)?))
        })? {
            let (subject, bytes) = row?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if let Some(i) = text.find("\"name\":\"") {
                let rest = &text[i + 8..];
                if let Some(j) = rest.find('"') {
                    live.entry(rest[..j].to_string())
                        .or_default()
                        .push(subject.unwrap_or_default());
                }
            }
        }
        for (uid, name) in &names {
            let me = uid_hex(uid);
            if live.get(name).is_some_and(|v| v.iter().any(|s| *s != me)) {
                return Ok(false);
            }
        }
    }
    // (3) no held op waits on one of these
    {
        let mut q = conn.prepare("SELECT missing FROM team_held")?;
        let missing: HashSet<Vec<u8>> = q
            .query_map([], |r| r.get::<_, Vec<u8>>(0))?
            .collect::<std::result::Result<_, _>>()?;
        if new_ops.iter().any(|h| missing.contains(&h[..])) {
            return Ok(false);
        }
    }
    // (4) fork evidence unchanged since the last full settle
    if crate::team::effects::forks_changed(conn)? {
        return Ok(false);
    }
    // an op that was void for an unknown uid may have been waiting for a creator among these
    let waiting: bool = conn
        .query_row(
            "SELECT 1 FROM sync_ops WHERE reason = 'team-void:uid' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(!waiting)
}

/// Device-local tables: first-seen time of shared hosts and the ledger of approved hops. The only users of a
/// clock; `settle` never touches them and no rule reads them.
pub(crate) fn update_local_tables(conn: &Connection, local_now: i64) -> Result<()> {
    // first time this device saw each live host uid in the content log
    let mut subjects: Vec<String> = Vec::new();
    {
        let mut s = conn.prepare(
            "SELECT DISTINCT subject FROM sync_ops
             WHERE kind = 'HostUpsert' AND subject IS NOT NULL AND state IN ('applied','approved')",
        )?;
        for r in s.query_map([], |r| r.get::<_, String>(0))? {
            subjects.push(r?);
        }
    }
    for s in subjects {
        if let Some(uid) = sshub_sync_proto::uid::uid_from_hex(&s) {
            conn.execute(
                "INSERT OR IGNORE INTO team_first_seen (host_uid, first_seen) VALUES (?1, ?2)",
                params![&uid[..], local_now],
            )?;
        }
    }
    Ok(())
}

// ---- the questions other lanes ask of the log -----------------------------------------------------------

/// The model of the log as it stands now: the answers below are those of a full settle.
fn snapshot(conn: &Connection) -> Result<(Ctx, HashSet<Hash>, Model)> {
    let (kind, domain) = domain_gate::kind_of(conn)?;
    let domain = domain.ok_or_else(|| anyhow::anyhow!("not a team database"))?;
    let ctx = Ctx::load(conn, kind, domain, None)?;
    let (valid, m, _) = fixpoint(&ctx);
    Ok((ctx, valid, m))
}

/// `chain_len(grant)`: 1 for the genesis, `1 + chain_len(basis)` below it; `None` when the grant is not valid.
pub fn chain_len(conn: &Connection, g: &GrantRef) -> Result<Option<u32>> {
    let (_, _, m) = snapshot(conn)?;
    Ok(model::grant_of(&m, g).map(|x| x.chain))
}

/// `rank_at(op)`: the chain length of the grant the op names as its basis, frozen at signing.
pub fn rank_at(conn: &Connection, g: &GrantRef) -> Result<Option<u32>> {
    chain_len(conn, g)
}

/// `k_eff = min(k, active admin or owner members other than the one the operation concerns)`.
pub fn k_eff(conn: &Connection, concerning: &MemberId) -> Result<u8> {
    let (_, _, m) = snapshot(conn)?;
    Ok(m.k_eff(Some(concerning), None))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CutVerdict {
    Valid,
    Void(&'static str),
    Held,
}

/// Would `signer` (at `signer_seq`, relying on `signer_basis`) be allowed to cut `cut.device`?
pub fn may_cut(
    conn: &Connection,
    signer: &DeviceId,
    signer_basis: &GrantRef,
    cut: &Cut,
    signer_seq: u64,
) -> Result<CutVerdict> {
    let (ctx, valid, m) = snapshot(conn)?;
    let ev = Ev::new(&ctx, &m, &valid, HashSet::new());
    Ok(
        match ev.cut_question(signer, signer_basis, cut, signer_seq) {
            Ok(()) => CutVerdict::Valid,
            Err(AuthState::Void(c)) => CutVerdict::Void(c),
            Err(AuthState::Held { .. }) => CutVerdict::Held,
            Err(AuthState::Applied) => CutVerdict::Valid,
        },
    )
}

/// The authority state of one op as the log stands (a full settle's view, before human decisions).
pub fn validity(
    conn: &Connection,
    kind: DomainKind,
    domain: DomainId,
    op: &OpView<'_>,
) -> Result<AuthState> {
    let ctx = Ctx::load(conn, kind, domain, None)?;
    let (valid, m, _) = fixpoint(&ctx);
    let ev = Ev::new(&ctx, &m, &valid, Ev::created_in(&ctx));
    match ctx.rec(&op.hash) {
        Some(r) => Ok(ev.verdict(r)),
        None => {
            // an op not stored yet: judge it as if it were
            let rec = model::Rec {
                hash: op.hash,
                op: op.op.clone(),
                state: State::Pending,
                reason: None,
                received_at: 0,
                bytes: 0,
            };
            Ok(ev.verdict(&rec))
        }
    }
}

/// Everything a settle derived, for the projection tests and the roster read side.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn model_of(conn: &Connection) -> Result<Model> {
    Ok(snapshot(conn)?.2)
}
