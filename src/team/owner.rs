//! Owner transfer builders (design 4.3, plan 3.8b and 3.15 item 1). The rules live in `authority`; this file
//! only builds the ops from local state.
//!
//! `transfer` is the owner's direct `OwnerTransfer`. The majority path: each admin signs his OWN
//! `OwnerTransferPropose` (with `owner_seen` = the newest seq this store holds of each owner device) and his
//! OWN `OwnerTransferConfirm` (naming his propose); the transfer takes effect when a strict majority of the
//! other active admins have valid confirms. An owner device signs `OwnerTransferCancel`; it is valid iff its
//! seq is above the `owner_seen` of the propose it names, whatever the confirm states and whenever it arrives.

use anyhow::{anyhow, bail, Result};
use rusqlite::{Connection, OptionalExtension};
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::*;

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::team::{domain, roster};

/// An op hash from a full 64-hex string or a unique prefix of at least 8 hex characters among the local ops.
pub fn resolve_op(conn: &Connection, prefix: &str) -> Result<[u8; 32]> {
    let p = prefix.trim().to_ascii_lowercase();
    if p.len() < 8
        || p.len() > 64
        || !p
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("an op is named by its hash or at least 8 hex characters of it");
    }
    let mut s = conn
        .prepare("SELECT op_hash FROM sync_ops WHERE hex(op_hash) LIKE upper(?1) || '%' LIMIT 2")?;
    let hits: Vec<Vec<u8>> = s
        .query_map([&p], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    match hits.len() {
        0 => bail!("no such op"),
        1 => hits[0]
            .clone()
            .try_into()
            .map_err(|_| anyhow!("stored hash length")),
        _ => bail!("{p} is ambiguous: use more characters"),
    }
}

fn setup(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<(LauncherStore, crate::sync::crypto::DeviceIdentity, DeviceId)> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let db = domain::open(paths, team, team, DomainKind::Roster)?;
    Ok((db, id, me))
}

/// The owner member and the newest seq this store holds of each of his devices.
fn owner_seen(conn: &Connection) -> Result<Vec<SeqSeen>> {
    let owner: String = conn.query_row(
        "SELECT value FROM team_policy WHERE key = 'owner'",
        [],
        |r| r.get(0),
    )?;
    let owner = DomainId::parse(&owner).map_err(|e| anyhow!(e))?;
    let mut s = conn.prepare(
        "SELECT DISTINCT m.device_id FROM team_members m WHERE m.member_id = ?1 AND m.role <> 'relay' ORDER BY m.device_id",
    )?;
    let devs: Vec<String> = s
        .query_map([&owner.0[..]], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = Vec::new();
    for d in devs {
        let seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM sync_chain_heads WHERE device_id = ?1",
                [&d],
                |r| r.get(0),
            )
            .optional()?;
        out.push(SeqSeen {
            device: d,
            seq: seq.unwrap_or(0).max(0) as u64,
        });
    }
    Ok(out)
}

/// The owner's direct transfer.
pub fn transfer(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    new_owner: &MemberId,
) -> Result<Op> {
    let (db, id, me) = setup(paths, store, team)?;
    let basis = db.with_conn(|c| roster::my_grant(c, &me))?;
    roster::append(
        &db,
        &id,
        OpBody::Team(TeamOp::OwnerTransfer {
            new_owner: *new_owner,
            basis,
        }),
    )
}

/// An admin's vote to depose the owner in favour of `new_owner`.
pub fn propose(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    new_owner: &MemberId,
) -> Result<Op> {
    let (db, id, me) = setup(paths, store, team)?;
    let (seen, basis) = db.with_conn(|c| Ok((owner_seen(c)?, roster::my_grant(c, &me)?)))?;
    roster::append(
        &db,
        &id,
        OpBody::Team(TeamOp::OwnerTransferPropose {
            new_owner: *new_owner,
            owner_seen: seen,
            basis,
        }),
    )
}

/// The propose op `propose` names, as `(hash, new_owner)`.
fn propose_info(conn: &Connection, hash: &[u8; 32]) -> Result<MemberId> {
    let row: Option<(Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT canonical, signature FROM sync_ops WHERE op_hash = ?1",
            [&hash[..]],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (c, s) = row.ok_or_else(|| anyhow!("no such op"))?;
    let sig: [u8; 64] = s.try_into().map_err(|_| anyhow!("signature length"))?;
    match sshub_sync_proto::oplog::Op::from_canonical(&c, sig)?.body {
        OpBody::Team(TeamOp::OwnerTransferPropose { new_owner, .. }) => Ok(new_owner),
        _ => bail!("that op is not an owner-change proposal"),
    }
}

/// An admin's confirmation. It names HIS OWN proposal for the same new owner (propose first when he has none).
pub fn confirm(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    propose: &str,
) -> Result<Op> {
    let (db, id, me) = setup(paths, store, team)?;
    let (own, basis) = db.with_conn(|c| {
        let named = resolve_op(c, propose)?;
        let new_owner = propose_info(c, &named)?;
        // his own proposal for that owner
        let mut s = c.prepare("SELECT op_hash FROM sync_ops WHERE kind = 'OwnerTransferPropose' AND device_id = ?1 ORDER BY seq DESC")?;
        let mine: Vec<Vec<u8>> = s.query_map([&me], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        for h in mine {
            let h: [u8; 32] = h.try_into().map_err(|_| anyhow!("stored hash length"))?;
            if propose_info(c, &h)? == new_owner {
                return Ok((h, roster::my_grant(c, &me)?));
            }
        }
        bail!("you have not proposed this change yourself: run the proposal first")
    })?;
    roster::append(
        &db,
        &id,
        OpBody::Team(TeamOp::OwnerTransferConfirm {
            propose: own,
            basis,
        }),
    )
}

/// An owner device cancels a proposal (its seq must be above the one the proposal saw).
pub fn cancel(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    propose: &str,
) -> Result<Op> {
    let (db, id, _) = setup(paths, store, team)?;
    let hash = db.with_conn(|c| {
        let h = resolve_op(c, propose)?;
        propose_info(c, &h)?;
        Ok(h)
    })?;
    roster::append(
        &db,
        &id,
        OpBody::Team(TeamOp::OwnerTransferCancel { propose: hash }),
    )
}
