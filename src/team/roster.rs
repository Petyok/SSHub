//! The roster read side (plan 3.6) and the verb producers owned by lane A (plan 3.8b): `append`, `space_create`,
//! `set_role`, `build_cut`, `removal_preview`, `remove_member`, `leave`. Readers touch only the derived tables
//! of a team database; builders append through `append`, which judges the op with the authority function
//! BEFORE signing, so an honest client never signs an op that the log would store void.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use sshub_sync_proto::crypto::DevicePublic;
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::*;

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::{self, DomainKind};
use crate::team::authority::{self, AuthState, OpView};
use crate::team::domain;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Active,
    Cut,
    Held,
}

impl MemberState {
    fn parse(s: &str) -> MemberState {
        match s {
            "cut" => MemberState::Cut,
            "held" => MemberState::Held,
            _ => MemberState::Active,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemberRow {
    pub member: MemberId,
    /// The name the member was added under (his first device's name).
    pub member_name: String,
    pub device: DeviceId,
    pub name: String,
    pub role: Role,
    pub state: MemberState,
    pub is_recovery: bool,
    pub chain_len: u32,
}

/// An op the authority function would store void or hold: the refusal of an honest builder (nothing was
/// signed or stored). `code` is the stable reason, for example `cosign-later` or `role`.
#[derive(Clone, Debug)]
pub struct Refused {
    pub code: &'static str,
    pub held: bool,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "team-void:{}", self.code)
    }
}

impl std::error::Error for Refused {}

fn id8(b: Vec<u8>) -> Result<DomainId> {
    let a: [u8; 8] = b.try_into().map_err(|_| anyhow!("stored id length"))?;
    Ok(DomainId(a))
}

fn h32(b: Vec<u8>) -> Result<[u8; 32]> {
    b.try_into().map_err(|_| anyhow!("stored hash length"))
}

// ---- readers ---------------------------------------------------------------------------------------------

const MEMBERS_SQL: &str = "
SELECT m.device_id, m.member_id, m.name, m.role, m.state, m.is_recovery, m.chain_len,
       (SELECT d.name FROM team_members d WHERE d.member_id = m.member_id AND d.role <> 'relay'
          ORDER BY d.chain_len, d.added_op LIMIT 1)
FROM team_members m
WHERE m.role <> 'relay'
  AND m.from_seq = (SELECT MAX(x.from_seq) FROM team_members x WHERE x.device_id = m.device_id)
ORDER BY 8, m.name, m.device_id";

fn read_members(conn: &Connection) -> Result<Vec<MemberRow>> {
    let mut s = conn.prepare(MEMBERS_SQL)?;
    let rows = s.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (device, member, name, role, state, rec, chain, member_name) = row?;
        out.push(MemberRow {
            member: id8(member)?,
            member_name,
            device,
            name,
            role: Role::parse(&role).ok_or_else(|| anyhow!("stored role"))?,
            state: MemberState::parse(&state),
            is_recovery: rec != 0,
            chain_len: chain.max(0) as u32,
        });
    }
    Ok(out)
}

/// Every device of every member, the relay excluded, cut ones included (`team members --all`).
pub fn members(store: &LauncherStore) -> Result<Vec<MemberRow>> {
    store.with_conn(read_members)
}

/// Members and the relay that may open a session on the Hub: the input of the key renderer.
pub fn live_devices(store: &LauncherStore) -> Result<Vec<(DeviceId, [u8; 32])>> {
    store.with_conn(|c| {
        let mut s = c.prepare("SELECT device_id, ed25519 FROM sync_devices WHERE status = 'operational' ORDER BY device_id")?;
        let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (d, k) = row?;
            out.push((d, h32(k)?));
        }
        Ok(out)
    })
}

#[derive(Clone, Debug)]
pub struct CutRow {
    pub device: DeviceId,
    /// The cut device's Ed25519 key (the goodbye door matches its key line).
    pub ed25519: [u8; 32],
    pub by: DeviceId,
    pub by_name: String,
    pub at: i64,
    pub team_name: String,
    /// Canonical bytes of the cutting op followed by its 64-byte signature: the goodbye door's proof.
    pub chain_link: Vec<u8>,
}

/// Devices cut within `within_secs` before `now` (the cutting op's own time: display, never authority).
pub fn cut_recently(store: &LauncherStore, now: i64, within_secs: i64) -> Result<Vec<CutRow>> {
    store.with_conn(|c| {
        let team_name: String = c
            .query_row("SELECT value FROM team_policy WHERE key = 'name'", [], |r| r.get(0))
            .optional()?
            .unwrap_or_default();
        let mut s = c.prepare(
            "SELECT m.device_id, m.cut_op, m.cut_at FROM team_members m
             WHERE m.state = 'cut' AND m.cut_op IS NOT NULL AND m.cut_at >= ?1
               AND m.from_seq = (SELECT MAX(x.from_seq) FROM team_members x WHERE x.device_id = m.device_id)",
        )?;
        let rows = s.query_map([now - within_secs], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (device, cut_op, at) = row?;
            let op: Option<(String, Vec<u8>, Vec<u8>)> = c
                .query_row(
                    "SELECT device_id, canonical, signature FROM sync_ops WHERE op_hash = ?1",
                    [&cut_op[..]],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((by, mut canonical, sig)) = op else { continue };
            canonical.extend_from_slice(&sig);
            let by_name: String = c
                .query_row("SELECT name FROM sync_devices WHERE device_id = ?1", [&by], |r| r.get(0))
                .optional()?
                .unwrap_or_default();
            let key: Vec<u8> = c.query_row(
                "SELECT ed25519 FROM sync_devices WHERE device_id = ?1",
                [&device],
                |r| r.get(0),
            )?;
            out.push(CutRow {
                ed25519: h32(key)?,
                device,
                by,
                by_name,
                at,
                team_name: team_name.clone(),
                chain_link: canonical,
            });
        }
        Ok(out)
    })
}

/// The role of an active device; `None` when it is cut or unknown.
pub fn role_of(store: &LauncherStore, device: &DeviceId) -> Result<Option<Role>> {
    store.with_conn(|c| {
        let r: Option<(String, String)> = c
            .query_row(
                "SELECT role, state FROM team_members WHERE device_id = ?1 ORDER BY from_seq DESC LIMIT 1",
                [device],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match r {
            Some((role, state)) if state != "cut" => Role::parse(&role),
            _ => None,
        })
    })
}

#[derive(Clone, Debug)]
pub struct SpaceRow {
    pub share: ShareId,
    pub name: String,
    pub creds: CredsMode,
    pub state: String,
}

pub fn spaces(roster: &LauncherStore) -> Result<Vec<SpaceRow>> {
    roster.with_conn(|c| {
        let mut s = c.prepare(
            "SELECT share_id, name, creds, state FROM team_spaces ORDER BY name, share_id",
        )?;
        let rows = s.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, creds, state) = row?;
            out.push(SpaceRow {
                share: id8(id)?,
                name,
                creds: CredsMode::parse(&creds).unwrap_or(CredsMode::None),
                state,
            });
        }
        Ok(out)
    })
}

pub fn space_members(share: &LauncherStore) -> Result<Vec<MemberRow>> {
    members(share)
}

#[derive(Clone, Debug)]
pub struct InviteRow {
    pub invite: InviteId,
    pub approver: Approver,
    pub role: Role,
    pub spaces: Vec<ShareId>,
    pub for_member: Option<MemberId>,
    pub expiry: i64,
    pub ssh_pub: [u8; 32],
    pub label: String,
    pub creator: DeviceId,
    pub state: String,
}

const INVITE_COLS: &str =
    "invite_id, approver, role, spaces, for_member, expiry, ssh_pub, label, creator, state";

fn invite_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<InviteRow> {
    let approver: String = r.get(1)?;
    let spaces: String = r.get(3)?;
    let for_member: Option<Vec<u8>> = r.get(4)?;
    let id: Vec<u8> = r.get(0)?;
    let ssh: Vec<u8> = r.get(6)?;
    let bad = |m: &str| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, m.into())
    };
    Ok(InviteRow {
        invite: id8(id).map_err(|e| bad(&e.to_string()))?,
        approver: if approver == "any" {
            Approver::Any
        } else {
            Approver::Device(approver)
        },
        role: Role::parse(&r.get::<_, String>(2)?).unwrap_or(Role::Reader),
        spaces: spaces
            .split(',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| DomainId::parse(s).ok())
            .collect(),
        for_member: match for_member {
            Some(b) => Some(id8(b).map_err(|e| bad(&e.to_string()))?),
            None => None,
        },
        expiry: r.get(5)?,
        ssh_pub: h32(ssh).map_err(|e| bad(&e.to_string()))?,
        label: r.get(7)?,
        creator: r.get(8)?,
        state: r.get(9)?,
    })
}

pub fn invite(roster: &LauncherStore, id: &InviteId) -> Result<Option<InviteRow>> {
    roster.with_conn(|c| {
        Ok(c.query_row(
            &format!("SELECT {INVITE_COLS} FROM team_invites WHERE invite_id = ?1"),
            [&id.0[..]],
            invite_row,
        )
        .optional()?)
    })
}

/// Every invite in state `open`. An EXPIRED invite is still listed (expiry is Hub hygiene, not authority: the
/// approver's clock decides at approval); callers compare `expiry` with their own clock. `_now` is kept for the
/// frozen signature.
pub fn open_invites(roster: &LauncherStore, _now: i64) -> Result<Vec<InviteRow>> {
    roster.with_conn(|c| {
        let mut s = c.prepare(&format!(
            "SELECT {INVITE_COLS} FROM team_invites WHERE state = 'open' ORDER BY expiry, invite_id"
        ))?;
        let rows = s.query_map([], invite_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    })
}

#[derive(Clone, Debug)]
pub struct TeamPolicy {
    pub name: String,
    pub preset: Preset,
    pub k: u8,
    pub k_eff: u8,
    pub min_format: u16,
    pub owner: MemberId,
}

pub fn policy(roster: &LauncherStore) -> Result<TeamPolicy> {
    roster.with_conn(|c| {
        let mut kv: BTreeMap<String, String> = BTreeMap::new();
        let mut s = c.prepare("SELECT key, value FROM team_policy")?;
        for row in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (k, v) = row?;
            kv.insert(k, v);
        }
        let get = |k: &str| kv.get(k).cloned().ok_or_else(|| anyhow!("team policy has no {k}"));
        let k: u8 = get("k")?.parse()?;
        // admin or owner members with an active device
        let admins: i64 = c.query_row(
            "SELECT COUNT(DISTINCT member_id) FROM team_members m WHERE role IN ('owner','admin') AND state <> 'cut'
               AND from_seq = (SELECT MAX(x.from_seq) FROM team_members x WHERE x.device_id = m.device_id)",
            [],
            |r| r.get(0),
        )?;
        Ok(TeamPolicy {
            name: get("name")?,
            preset: Preset::parse(&get("preset")?).ok_or_else(|| anyhow!("stored preset"))?,
            k,
            k_eff: (k as i64).min(admins) as u8,
            min_format: get("min_format")?.parse()?,
            owner: DomainId::parse(&get("owner")?).map_err(|e| anyhow!(e))?,
        })
    })
}

#[derive(Clone, Debug)]
pub struct HubRow {
    pub generation: u64,
    pub address: String,
    pub ssh_fp: [u8; 32],
    pub relay: DeviceId,
    pub op: [u8; 32],
}

/// The current `HubKey` chain tip.
pub fn hub(roster: &LauncherStore) -> Result<HubRow> {
    roster.with_conn(|c| {
        let r: (i64, String, Vec<u8>, String, Vec<u8>) = c
            .query_row(
                "SELECT generation, address, ssh_fp, relay_device, op_hash FROM team_hub WHERE valid = 1
                 ORDER BY generation DESC, op_hash LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow!("the roster has no Hub yet"))?;
        Ok(HubRow {
            generation: r.0.max(0) as u64,
            address: r.1,
            ssh_fp: h32(r.2)?,
            relay: r.3,
            op: h32(r.4)?,
        })
    })
}

#[derive(Clone, Debug)]
pub struct HeldRow {
    pub op: [u8; 32],
    pub device: DeviceId,
    pub seq: u64,
    pub missing: [u8; 32],
}

pub fn held(store: &LauncherStore) -> Result<Vec<HeldRow>> {
    store.with_conn(|c| {
        let mut s = c.prepare(
            "SELECT op_hash, device_id, seq, missing FROM team_held ORDER BY device_id, seq",
        )?;
        let rows = s.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (op, device, seq, missing) = row?;
            out.push(HeldRow {
                op: h32(op)?,
                device,
                seq: seq.max(0) as u64,
                missing: h32(missing)?,
            });
        }
        Ok(out)
    })
}

// ---- append ---------------------------------------------------------------------------------------------

/// The current grant of `device` in this database: the op that gave it its present role.
pub(crate) fn my_grant(conn: &Connection, device: &DeviceId) -> Result<GrantRef> {
    let g: Option<Vec<u8>> = conn
        .query_row(
            "SELECT grant_op FROM team_members WHERE device_id = ?1 ORDER BY from_seq DESC LIMIT 1",
            [device],
            |r| r.get(0),
        )
        .optional()?;
    let g = g.ok_or_else(|| anyhow!("this device is not a member of the team"))?;
    Ok(GrantRef {
        op: h32(g)?,
        device: device.clone(),
    })
}

/// The current grant of `device` (the `basis` of its next authority op).
pub fn basis_of(store: &LauncherStore, device: &DeviceId) -> Result<GrantRef> {
    store.with_conn(|c| my_grant(c, device))
}

fn chain_head(conn: &Connection, device: &DeviceId) -> Result<(u64, [u8; 32])> {
    let h: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT seq, op_hash FROM sync_chain_heads WHERE device_id = ?1",
            [device],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match h {
        Some((s, hash)) => (s.max(0) as u64, h32(hash)?),
        None => (0, [0u8; 32]),
    })
}

/// Judge `body` as the next op of `id` without signing or storing it.
fn pre_judge(conn: &Connection, id: &DeviceIdentity, body: &OpBody) -> Result<()> {
    let (kind, domain) = domain_gate::kind_of(conn)?;
    let Some(domain) = domain else { return Ok(()) };
    let device = id.public().device_id();
    let (seq, prev) = chain_head(conn, &device)?;
    let trial = Op {
        device_id: device,
        seq: seq + 1,
        lamport: 0,
        prev_hash: prev,
        timestamp: 0,
        epoch: 0,
        domain: Some(domain.0),
        alg: crate::sync::crypto::ALG_CURRENT,
        body: body.clone(),
        signature: [0u8; 64],
    };
    let hash = trial.hash();
    match authority::validity(conn, kind, domain, &OpView { op: &trial, hash })? {
        AuthState::Applied => Ok(()),
        AuthState::Void(code) => Err(Refused { code, held: false }.into()),
        AuthState::Held { .. } => Err(Refused {
            code: "held",
            held: true,
        }
        .into()),
    }
}

/// Append `body` as the next op of `id`. The op is judged first; a body the log would void is refused with a
/// downcastable [`Refused`] and nothing is signed. Content ops pass through too (publish).
pub fn append(store: &LauncherStore, id: &DeviceIdentity, body: OpBody) -> Result<Op> {
    store.with_conn(|c| pre_judge(c, id, &body))?;
    store.sync_append_local(id, body)
}

// ---- producers ------------------------------------------------------------------------------------------

fn relay_public(conn: &Connection, device: &DeviceId) -> Result<DevicePublic> {
    let r: (Vec<u8>, Vec<u8>, Vec<u8>) = conn.query_row(
        "SELECT ed25519, x25519, mlkem FROM sync_devices WHERE device_id = ?1",
        [device],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(DevicePublic {
        ed25519_pub: h32(r.0)?,
        x25519_pub: h32(r.1)?,
        mlkem_pub: r.2,
    })
}

pub(crate) fn my_member_of(conn: &Connection, device: &DeviceId) -> Result<(MemberId, String)> {
    my_member(conn, device)
}

fn my_member(conn: &Connection, device: &DeviceId) -> Result<(MemberId, String)> {
    let r: (Vec<u8>, String) = conn
        .query_row(
            "SELECT member_id, name FROM team_members WHERE device_id = ?1 ORDER BY from_seq DESC LIMIT 1",
            [device],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| anyhow!("this device is not a member of the team"))?;
    Ok((id8(r.0)?, r.1))
}

/// `team space create`: the roster `ShareCreate`, then the share database, whose genesis is the same op.
pub fn space_create(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    name: &str,
    creds: CredsMode,
) -> Result<ShareId> {
    if creds == CredsMode::Sealed {
        bail!("Saved passwords for a space need a later sshub; the space is hosts only");
    }
    let id = domain::identity(paths, store, team)?;
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let me = id.public().device_id();
    let (member, mname) = roster.with_conn(|c| my_member(c, &me))?;
    let mut nonce = [0u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut nonce);
    let share = ids::share_id(team, &nonce);
    let (basis, relay) = roster.with_conn(|c| {
        let relay: String = c.query_row(
            "SELECT relay_device FROM team_hub WHERE valid = 1 ORDER BY generation DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        Ok((my_grant(c, &me)?, relay_public(c, &relay)?))
    })?;
    let body = OpBody::Team(TeamOp::ShareCreate {
        share,
        nonce,
        name: name.to_string(),
        creds,
        relay,
        creator: Dev {
            member,
            device: id.public(),
            name: mname,
        },
        basis,
    });
    append(&roster, &id, body.clone())?;
    // the share log's seq 1 is this very op, signed by the creator in the share domain; the open
    // checks the roster
    let space = domain::open_share(paths, team, &share, &roster)?;
    append(&space, &id, body)?;
    Ok(share)
}

fn devices_of(conn: &Connection, member: &MemberId) -> Result<Vec<MemberRow>> {
    Ok(read_members(conn)?
        .into_iter()
        .filter(|r| r.member == *member)
        .collect())
}

/// The `Cut` of one device, every field from local state (plan 3.8b): the chain head this store holds, the
/// newest grant it saw, the admin grant for an admin target, the newest seen counter of that device.
pub fn build_cut(
    store: &LauncherStore,
    _signer: &DeviceIdentity,
    target: &DeviceId,
    keep_recovery: bool,
) -> Result<Cut> {
    store.with_conn(|c| {
        let (last_seq, last_hash) = chain_head(c, target)?;
        let grant = my_grant(c, target)?;
        let role: String = c.query_row(
            "SELECT role FROM team_members WHERE device_id = ?1 ORDER BY from_seq DESC LIMIT 1",
            [target],
            |r| r.get(0),
        )?;
        let admin = matches!(role.as_str(), "owner" | "admin");
        let counter: Option<i64> = c
            .query_row(
                "SELECT counter FROM team_seen WHERE device_id = ?1",
                [target],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        Ok(Cut {
            device: target.clone(),
            last_seq,
            last_hash,
            target_basis: admin.then(|| grant.clone()),
            target_role_basis: grant,
            last_seen_counter: counter.unwrap_or(0).max(0) as u64,
            void_recovery: !keep_recovery,
        })
    })
}

/// `team role`: one `MemberRoleSet` per domain the member is in.
pub fn set_role(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    role: Role,
) -> Result<Vec<Op>> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let mut ops = Vec::new();
    for (dom, kind) in domain::list(paths, team)? {
        let db = domain::open(paths, team, &dom, kind)?;
        let body = db.with_conn(|c| {
            let devs: Vec<MemberRow> = devices_of(c, member)?
                .into_iter()
                .filter(|d| d.state != MemberState::Cut)
                .collect();
            if devs.is_empty() {
                return Ok(None);
            }
            let mut boundaries = Vec::new();
            for d in &devs {
                let (seq, _) = chain_head(c, &d.device)?;
                boundaries.push(RoleBoundary {
                    device: d.device.clone(),
                    effective_after_seq: seq,
                });
            }
            let first = &devs[0];
            let trb = my_grant(c, &first.device)?;
            let admin_target = devs
                .iter()
                .any(|d| matches!(d.role, Role::Admin | Role::Owner));
            Ok(Some(OpBody::Team(TeamOp::MemberRoleSet {
                member: *member,
                role,
                devices: boundaries,
                target_basis: admin_target.then(|| trb.clone()),
                target_role_basis: trb,
                basis: my_grant(c, &me)?,
            })))
        })?;
        if let Some(body) = body {
            ops.push(append(&db, &id, body)?);
        }
    }
    Ok(ops)
}

#[derive(Clone, Debug)]
pub struct CascadeItem {
    pub member_name: String,
    pub added_by: String,
    pub added_at: i64,
}

#[derive(Clone, Debug)]
pub struct RemovalPreview {
    pub devices: Vec<DeviceId>,
    pub spaces: Vec<(ShareId, String)>,
    pub cascade: Vec<CascadeItem>,
    pub view_age_secs: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RemoveOpts {
    pub confirmed_stale: bool,
}

#[derive(Clone, Debug)]
pub struct RemovalReport {
    pub ops: Vec<Op>,
    pub spaces_done: u32,
    pub spaces_total: u32,
}

/// A view older than this many seconds, or no round at all, needs a second confirmation.
pub const STALE_VIEW_SECS: i64 = 300;

fn view_age(paths: &ProfilePaths, team: &TeamId) -> Option<i64> {
    let text =
        std::fs::read_to_string(domain::team_dir(paths, team).join("last_round.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let at = v.get("at")?.as_i64()?;
    Some((crate::store::now_ts() - at).max(0))
}

/// What removing `member` does, for the removal screen: his devices, the spaces he is in, and every member
/// that was admitted through him (their ops would be void too).
pub fn removal_preview(
    paths: &ProfilePaths,
    team: &TeamId,
    member: &MemberId,
) -> Result<RemovalPreview> {
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let (devices, cascade) = roster.with_conn(|c| {
        let devs = devices_of(c, member)?;
        let mut cut_by: BTreeSet<DeviceId> = devs.iter().map(|d| d.device.clone()).collect();
        let mut cascade = Vec::new();
        let mut done: BTreeSet<MemberId> = BTreeSet::new();
        done.insert(*member);
        loop {
            let mut grew = false;
            for r in read_members(c)? {
                if done.contains(&r.member) {
                    continue;
                }
                let by: Option<String> = c
                    .query_row(
                        "SELECT o.device_id FROM team_members m JOIN sync_ops o ON o.op_hash = m.added_op
                         WHERE m.device_id = ?1 ORDER BY m.from_seq LIMIT 1",
                        [&r.device],
                        |x| x.get(0),
                    )
                    .optional()?;
                if by.is_some_and(|b| cut_by.contains(&b)) {
                    let (at, by_name): (i64, String) = c.query_row(
                        "SELECT o.timestamp, COALESCE((SELECT name FROM sync_devices WHERE device_id = o.device_id), '')
                         FROM team_members m JOIN sync_ops o ON o.op_hash = m.added_op WHERE m.device_id = ?1 LIMIT 1",
                        [&r.device],
                        |x| Ok((x.get(0)?, x.get(1)?)),
                    )?;
                    cascade.push(CascadeItem { member_name: r.member_name.clone(), added_by: by_name, added_at: at });
                    done.insert(r.member);
                    for d in devices_of(c, &r.member)? {
                        cut_by.insert(d.device);
                    }
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        Ok((devs.into_iter().map(|d| d.device).collect::<Vec<_>>(), cascade))
    })?;
    let mut spaces = Vec::new();
    for sp in spaces_of(&roster)? {
        let Ok(db) = domain::open(paths, team, &sp.share, DomainKind::Share) else {
            continue;
        };
        let inside = db.with_conn(|c| Ok(!devices_of(c, member)?.is_empty()))?;
        if inside {
            spaces.push((sp.share, sp.name));
        }
    }
    Ok(RemovalPreview {
        devices,
        spaces,
        cascade,
        view_age_secs: view_age(paths, team),
    })
}

fn spaces_of(roster: &LauncherStore) -> Result<Vec<SpaceRow>> {
    spaces(roster)
}

fn all_cuts(db: &LauncherStore, id: &DeviceIdentity, member: &MemberId) -> Result<Vec<Cut>> {
    let devs = db.with_conn(|c| devices_of(c, member))?;
    let mut cuts = Vec::new();
    for d in devs.iter().filter(|d| d.state != MemberState::Cut) {
        cuts.push(build_cut(db, id, &d.device, false)?);
    }
    Ok(cuts)
}

/// `team remove <member>`: a `ShareMemberRemove` in every space he is in, then the roster `MemberRemove`.
/// A view older than [`STALE_VIEW_SECS`] needs `opts.confirmed_stale`.
pub fn remove_member(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    opts: RemoveOpts,
) -> Result<RemovalReport> {
    if !opts.confirmed_stale && view_age(paths, team).is_none_or(|a| a > STALE_VIEW_SECS) {
        return Err(Refused {
            code: "stale-view",
            held: false,
        }
        .into());
    }
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let mut ops = Vec::new();
    let mut done = 0u32;
    let mut total = 0u32;
    for sp in spaces(&roster)? {
        let Ok(db) = domain::open(paths, team, &sp.share, DomainKind::Share) else {
            continue;
        };
        let inside = db.with_conn(|c| {
            Ok(devices_of(c, member)?
                .iter()
                .any(|d| d.state != MemberState::Cut))
        })?;
        if !inside {
            continue;
        }
        total += 1;
        let cuts = all_cuts(&db, &id, member)?;
        let basis = db.with_conn(|c| my_grant(c, &me))?;
        ops.push(append(
            &db,
            &id,
            OpBody::Team(TeamOp::ShareMemberRemove {
                share: sp.share,
                member: *member,
                cuts,
                basis,
            }),
        )?);
        done += 1;
    }
    let cuts = all_cuts(&roster, &id, member)?;
    let basis = roster.with_conn(|c| my_grant(c, &me))?;
    ops.push(append(
        &roster,
        &id,
        OpBody::Team(TeamOp::MemberRemove {
            member: *member,
            cuts,
            basis,
        }),
    )?);
    Ok(RemovalReport {
        ops,
        spaces_done: done,
        spaces_total: total,
    })
}

/// `team remove <member> --device <id>`: one device of that member (rules a, b, d). Roster only: a space
/// follows the roster.
pub fn remove_device(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    device: &DeviceId,
    opts: RemoveOpts,
) -> Result<Op> {
    if !opts.confirmed_stale && view_age(paths, team).is_none_or(|a| a > STALE_VIEW_SECS) {
        return Err(Refused {
            code: "stale-view",
            held: false,
        }
        .into());
    }
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let cut = build_cut(&roster, &id, device, false)?;
    let basis = roster.with_conn(|c| my_grant(c, &me))?;
    append(
        &roster,
        &id,
        OpBody::Team(TeamOp::MemberRemove {
            member: *member,
            cuts: vec![cut],
            basis,
        }),
    )
}

/// The roster's ACTIVE owner and admin devices as the share authority's local input (`sync_meta
/// share_roster_devices`, JSON `[[device, member_hex16, role]]`): only a restored owner or admin device can add
/// itself to a space (Q8). Written into a share database by whoever holds both databases (this device after a
/// recovery, the engine and the Hub after a roster settle).
pub fn write_share_roster_devices(roster: &LauncherStore, share: &LauncherStore) -> Result<()> {
    let rows: Vec<(String, String, String)> = members(roster)?
        .into_iter()
        .filter(|m| m.state == MemberState::Active && matches!(m.role, Role::Owner | Role::Admin))
        .map(|m| (m.device, m.member.hex(), m.role.as_str().to_string()))
        .collect();
    let json = serde_json::to_string(&rows)?;
    share.with_conn(|c| {
        c.execute(
            "INSERT OR REPLACE INTO sync_meta (key, value) VALUES ('share_roster_devices', ?1)",
            [json.as_bytes()],
        )?;
        Ok(())
    })
}

/// True when `device` may open a round on this space to add ITSELF (Q8): it is an active owner or admin device in
/// the roster, not yet in the space log, and its member is an active admin of the space through another device.
/// The Hub admits such a device for the space (read and push) and accepts exactly its one self-signed
/// `ShareMemberAdd`; nothing else.
pub fn share_self_add_eligible(
    roster: &LauncherStore,
    share: &LauncherStore,
    device: &DeviceId,
) -> Result<bool> {
    let Some(row) = members(roster)?
        .into_iter()
        .find(|m| m.device == *device && m.state == MemberState::Active)
    else {
        return Ok(false);
    };
    if !matches!(row.role, Role::Owner | Role::Admin) {
        return Ok(false);
    }
    let rows = space_members(share)?;
    Ok(!rows.iter().any(|r| r.device == *device)
        && rows.iter().any(|r| {
            r.member == row.member && r.state == MemberState::Active && r.role == Role::Admin
        }))
}

/// `team space add-device <device>`: a space admin adds a device of a member to every space that member is in.
/// A device joins a space only through a `ShareMemberAdd` in that space's own log (the log is self-contained), so
/// a device added to the roster alone (a recovery-added device, whose role is held at writer) has no spaces until
/// an admin of each space does this. The device gets the member's role in the space, at most writer.
pub fn space_device_add(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    device: &DeviceId,
) -> Result<Vec<Op>> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let row = members(&roster)?
        .into_iter()
        .find(|r| r.device == *device && r.state != MemberState::Cut)
        .ok_or_else(|| anyhow!("that is not a device of this team"))?;
    let public = roster
        .sync_devices()?
        .into_iter()
        .find(|d| d.id == *device)
        .ok_or_else(|| anyhow!("that device has no key on record"))?
        .public;
    let mut out = Vec::new();
    for sp in spaces(&roster)? {
        let Ok(sdb) = domain::open_share(paths, team, &sp.share, &roster) else {
            continue;
        };
        let rows = space_members(&sdb)?;
        let Some(theirs) = rows
            .iter()
            .find(|r| r.member == row.member && r.state == MemberState::Active)
        else {
            continue;
        };
        let admin_here = rows.iter().any(|r| {
            r.device == me
                && r.state == MemberState::Active
                && matches!(r.role, Role::Admin | Role::Owner)
        });
        if !admin_here || rows.iter().any(|r| r.device == *device) {
            continue;
        }
        let role = match theirs.role {
            Role::Reader => Role::Reader,
            _ => Role::Writer,
        };
        let basis = crate::team::invite::signer_basis(&sdb, &me)?;
        out.push(append(
            &sdb,
            &id,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share: sp.share,
                members: vec![ShareMember {
                    member: row.member,
                    device: public.clone(),
                    name: row.name.clone(),
                    role,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: sdb.sync_state_hash()?,
                rotate: None,
                pending_rewrap: Vec::new(),
                history_links: Vec::new(),
                grants: Vec::new(),
                basis,
            }),
        )?);
    }
    Ok(out)
}

/// `team leave`: the member cuts his own devices in every space and in the roster. A sole owner is refused.
pub fn leave(paths: &ProfilePaths, store: &dyn PasswordStore, team: &TeamId) -> Result<Op> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let (member, _) = roster.with_conn(|c| my_member(c, &me))?;
    // judge the roster op first: nothing is changed when the owner may not leave
    let cuts = all_cuts(&roster, &id, &member)?;
    let basis = roster.with_conn(|c| my_grant(c, &me))?;
    let body = OpBody::Team(TeamOp::MemberRemove {
        member,
        cuts,
        basis,
    });
    roster.with_conn(|c| pre_judge(c, &id, &body))?;
    for sp in spaces(&roster)? {
        let Ok(db) = domain::open(paths, team, &sp.share, DomainKind::Share) else {
            continue;
        };
        let inside = db.with_conn(|c| {
            Ok(devices_of(c, &member)?
                .iter()
                .any(|d| d.state != MemberState::Cut))
        })?;
        if !inside {
            continue;
        }
        let cuts = all_cuts(&db, &id, &member)?;
        let basis = db.with_conn(|c| my_grant(c, &me))?;
        append(
            &db,
            &id,
            OpBody::Team(TeamOp::ShareMemberRemove {
                share: sp.share,
                member,
                cuts,
                basis,
            }),
        )?;
    }
    append(&roster, &id, body)
}

/// `team policy --min-format N`: refused above this build's format (`team::team_format`, hook-aware).
pub fn set_min_format(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    min_format: u16,
) -> Result<Op> {
    if min_format > crate::team::team_format() {
        return Err(Refused {
            code: "format-newer",
            held: false,
        }
        .into());
    }
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    let basis = roster.with_conn(|c| my_grant(c, &me))?;
    append(
        &roster,
        &id,
        OpBody::Team(TeamOp::TeamPolicySet {
            min_format: Some(min_format),
            admin_cosign_k: None,
            basis,
        }),
    )
}
