//! What a settle writes: the derived `team_*` tables and the `sync_devices` projection, rebuilt from the
//! model inside `authority::settle`, never patched (plan 3.9, B5). The local tables are not touched here.

use anyhow::Result;
use rusqlite::{params, Connection};
use sshub_sync_proto::team::*;

use super::authority::model::{Ctx, DevInfo, Hash, Model, Rec};
use super::authority::Outcome;
use crate::sync::oplog::merge::State;

fn eff(o: &Outcome) -> bool {
    matches!(o.state, State::Applied | State::Approved)
}

fn approver_text(a: &Approver) -> String {
    match a {
        Approver::Any => "any".to_string(),
        Approver::Device(d) => d.clone(),
    }
}

fn spaces_text(s: &[ShareId]) -> String {
    s.iter().map(|x| x.hex()).collect::<Vec<_>>().join(",")
}

fn ts_of(ctx: &Ctx, h: &Hash) -> Option<i64> {
    ctx.rec(h).map(|r| r.op.timestamp)
}

pub(crate) fn rebuild(conn: &Connection, ctx: &Ctx, m: &Model, outs: &[Outcome]) -> Result<()> {
    for t in super::migrate_team::DERIVED_TABLES {
        conn.execute(&format!("DELETE FROM {t}"), [])?;
    }
    members(conn, ctx, m)?;
    for ((op, dev), g) in &m.grants {
        conn.execute(
            "INSERT OR REPLACE INTO team_grants (op_hash, device_id, role, chain_len, valid) VALUES (?1, ?2, ?3, ?4, 1)",
            params![&op[..], dev, g.role.as_str(), g.chain],
        )?;
    }
    let mut policy: Vec<(&str, String)> = vec![
        ("name", m.name.clone()),
        ("k", m.k.to_string()),
        ("min_format", m.min_format.to_string()),
        (
            "creds",
            m.creds.unwrap_or(CredsMode::None).as_str().to_string(),
        ),
    ];
    if let Some(p) = m.preset {
        policy.push(("preset", p.as_str().to_string()));
    }
    if let Some(o) = &m.owner_member {
        policy.push(("owner", o.hex()));
    }
    if let Some(a) = &m.space_allow {
        policy.push(("allow", a.join("\n")));
    }
    for (k, v) in policy {
        conn.execute(
            "INSERT OR REPLACE INTO team_policy (key, value) VALUES (?1, ?2)",
            params![k, v],
        )?;
    }
    for s in m.spaces.values() {
        conn.execute(
            "INSERT OR REPLACE INTO team_spaces (share_id, name, creds, op_hash, state) VALUES (?1, ?2, ?3, ?4, 'active')",
            params![&s.share.0[..], s.name, s.creds.as_str(), &s.op[..]],
        )?;
    }
    for (id, i) in &m.invites {
        let state = if i.used_by.is_some() {
            "used"
        } else if i.revoked {
            "revoked"
        } else {
            "open"
        };
        conn.execute(
            "INSERT OR REPLACE INTO team_invites (invite_id, approver, role, spaces, for_member, expiry, ssh_pub,
               label, creator, op_hash, state, used_by) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                &id.0[..],
                approver_text(&i.approver),
                i.role.as_str(),
                spaces_text(&i.spaces),
                i.for_member.map(|f| f.0.to_vec()),
                i.expiry,
                &i.ssh_pub[..],
                i.label,
                i.creator,
                &i.op[..],
                state,
                i.used_by.map(|h| h.to_vec()),
            ],
        )?;
    }
    for h in &m.hubs {
        conn.execute(
            "INSERT OR REPLACE INTO team_hub (generation, address, ssh_fp, relay_device, op_hash, valid) VALUES (?1,?2,?3,?4,?5,1)",
            params![h.generation as i64, h.address, &h.ssh_fp[..], h.relay, &h.op[..]],
        )?;
    }
    for (r, o) in ctx.recs.iter().zip(outs) {
        if let Some(missing) = o.held {
            conn.execute(
                "INSERT OR REPLACE INTO team_held (op_hash, device_id, seq, missing, bytes, received_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![&r.hash[..], r.op.device_id, r.op.seq as i64, &missing[..], r.bytes as i64, r.received_at],
            )?;
        }
    }
    for f in &m.owner_folds {
        conn.execute(
            "INSERT OR REPLACE INTO team_owner (op_hash, kind, new_owner, owner_seen, state) VALUES (?1,?2,?3,?4,?5)",
            params![&f.op[..], f.kind, &f.new_owner.0[..], f.owner_seen, f.state],
        )?;
    }
    recovery(conn, ctx, m)?;
    for (op, removal, reason, by) in &m.exposure {
        conn.execute(
            "INSERT OR REPLACE INTO team_exposure_ack (op_hash, removal, reason, by_device) VALUES (?1,?2,?3,?4)",
            params![&op[..], &removal[..], reason, by],
        )?;
    }
    pins(conn, ctx, outs)?;
    sync_devices(conn, m)?;
    Ok(())
}

fn cut_info(ctx: &Ctx, m: &Model, d: &DevInfo) -> Option<(Hash, u64, Option<i64>)> {
    m.cuts_of(&d.device)
        .min_by_key(|c| (c.last_seq, c.op))
        .map(|c| (c.op, c.last_seq, ts_of(ctx, &c.op)))
}

fn members(conn: &Connection, ctx: &Ctx, m: &Model) -> Result<()> {
    for d in m.devices.values() {
        let cut = cut_info(ctx, m, d);
        // a recovery device of an admin or owner member holds writer level until the others confirm
        let held = d.via_recovery
            && d.epochs.last().is_some_and(|e| e.role == Role::Writer)
            && m.grants
                .get(&(d.added_op, d.device.clone()))
                .and_then(|g| g.base.as_ref())
                .and_then(|b| m.grants.get(b))
                .is_some_and(|g| matches!(g.role, Role::Admin | Role::Owner));
        let state = if cut.is_some() {
            "cut"
        } else if held {
            "held"
        } else {
            "active"
        };
        for e in &d.epochs {
            let g = m.grants.get(&(e.grant, d.device.clone()));
            conn.execute(
                "INSERT OR REPLACE INTO team_members (device_id, member_id, name, role, from_seq, basis_op, basis_dev,
                   chain_len, state, is_recovery, via_recovery, cut_op, cut_last_seq, cut_at, added_op, grant_op)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![
                    d.device,
                    &d.member.0[..],
                    d.name,
                    e.role.as_str(),
                    e.from_seq as i64,
                    g.and_then(|g| g.base.as_ref()).map(|b| b.0.to_vec()),
                    g.and_then(|g| g.base.as_ref()).map(|b| b.1.clone()),
                    g.map_or(d.first_chain, |g| g.chain),
                    state,
                    d.recovery as i64,
                    d.via_recovery as i64,
                    cut.map(|c| c.0.to_vec()),
                    cut.map(|c| c.1 as i64),
                    cut.and_then(|c| c.2),
                    &d.added_op[..],
                    &e.grant[..],
                ],
            )?;
        }
    }
    Ok(())
}

fn recovery(conn: &Connection, ctx: &Ctx, m: &Model) -> Result<()> {
    let mut best: std::collections::BTreeMap<MemberId, &super::authority::model::RecoveryInfo> =
        Default::default();
    for r in &m.recoveries {
        let live = |x: &super::authority::model::RecoveryInfo| !x.dead && x.replaced_by.is_none();
        let take = match best.get(&r.member) {
            None => true,
            Some(b) => match (live(b), live(r)) {
                (true, false) => false,
                (false, true) => true,
                _ => r.op > b.op,
            },
        };
        if take {
            best.insert(r.member, r);
        }
    }
    for (member, r) in best {
        let state = if r.dead {
            "dead"
        } else if r.replaced_by.is_some() {
            "replaced"
        } else {
            "active"
        };
        let last_used: Option<i64> = ctx
            .recs
            .iter()
            .filter(|x| x.op.device_id == r.device)
            .map(|x| x.op.timestamp)
            .max();
        conn.execute(
            "INSERT OR REPLACE INTO team_recovery (member_id, recovery_device, registrar, op_hash, last_used, state) VALUES (?1,?2,?3,?4,?5,?6)",
            params![&member.0[..], r.device, r.registrar, &r.op[..], last_used, state],
        )?;
    }
    Ok(())
}

fn pins(conn: &Connection, ctx: &Ctx, outs: &[Outcome]) -> Result<()> {
    let mut best: std::collections::BTreeMap<[u8; 16], (&Rec, [u8; 32])> = Default::default();
    for (r, o) in ctx.recs.iter().zip(outs) {
        if !eff(o) {
            continue;
        }
        if let sshub_sync_proto::oplog::OpBody::Team(TeamOp::HostPin { host_uid, fp }) = &r.op.body
        {
            let better = best
                .get(host_uid)
                .is_none_or(|(b, _)| (r.op.seq, r.hash) > (b.op.seq, b.hash));
            if better {
                best.insert(*host_uid, (r, *fp));
            }
        }
    }
    for (uid, (r, fp)) in best {
        conn.execute(
            "INSERT OR REPLACE INTO team_pins (host_uid, fp, op_hash) VALUES (?1,?2,?3)",
            params![&uid[..], &fp[..], &r.hash[..]],
        )?;
    }
    Ok(())
}

/// B5: active member -> holder/attended/terminal/sas, relay -> mirror/unattended, cut -> `revoked`
/// (never through `DeviceRevoke`, never `compromised`). `last_seen` survives.
fn sync_devices(conn: &Connection, m: &Model) -> Result<()> {
    let tip_relay = m.tip_hub().map(|h| h.relay.clone());
    let mut keep: Vec<&String> = Vec::new();
    for d in m.devices.values() {
        keep.push(&d.device);
        let (role, attendance) = if d.relay {
            ("mirror", "unattended")
        } else {
            ("holder", "attended")
        };
        let revoked = if d.relay {
            tip_relay.as_ref().is_some_and(|t| t != &d.device) || m.is_cut(&d.device)
        } else {
            m.is_cut(&d.device)
        };
        conn.execute(
            "INSERT INTO sync_devices (device_id, ed25519, x25519, mlkem, name, role, kind, attendance, status, exempt,
               wrap_epoch, verified_by, last_seen)
             VALUES (?1,?2,?3,?4,?5,?6,'terminal',?7,?8,0,0,'sas',0)
             ON CONFLICT(device_id) DO UPDATE SET ed25519 = excluded.ed25519, x25519 = excluded.x25519,
               mlkem = excluded.mlkem, name = excluded.name, role = excluded.role, kind = excluded.kind,
               attendance = excluded.attendance, status = excluded.status, verified_by = excluded.verified_by",
            params![
                d.device,
                &d.public.ed25519_pub[..],
                &d.public.x25519_pub[..],
                &d.public.mlkem_pub[..],
                d.name,
                role,
                attendance,
                if revoked { "revoked" } else { "operational" },
            ],
        )?;
    }
    let mut stmt = conn.prepare("SELECT device_id FROM sync_devices")?;
    let all: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;
    for id in all {
        if !keep.contains(&&id) {
            conn.execute("DELETE FROM sync_devices WHERE device_id = ?1", params![id])?;
        }
    }
    Ok(())
}

const FORKS_KEY: &str = "team_forks_settled";

fn fork_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM team_forks", [], |r| r.get(0))?)
}

/// A full settle has seen the current fork evidence.
pub(crate) fn set_forks_seen(conn: &Connection) -> Result<()> {
    let n = fork_count(conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
        params![FORKS_KEY, n.to_string().into_bytes()],
    )?;
    Ok(())
}

/// Fork evidence arrived since the last full settle.
pub(crate) fn forks_changed(conn: &Connection) -> Result<bool> {
    use rusqlite::OptionalExtension;
    let seen: Option<Vec<u8>> = conn
        .query_row(
            "SELECT value FROM sync_meta WHERE key = ?1",
            [FORKS_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let seen: i64 = seen
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok(fork_count(conn)? != seen)
}
