//! The derived authority model of one team domain: everything the rules of `eval.rs` and the table
//! projection need, rebuilt from the set of VALID authority ops (plan 3.3). A pure function of that set
//! and of the op bytes: no clock, no arrival order, no state or reason of any row.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{anyhow, Result};
use rusqlite::Connection;
use sshub_sync_proto::crypto::DevicePublic;
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::*;

use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::merge::State;

pub(crate) type Hash = [u8; 32];
/// `(chain_len of the grant, op hash)`: smaller is more senior; the hash only separates two ops of one rank.
pub(crate) type Key = (u32, Hash);
/// Order of two admin admissions: grant rank, then signer device and its seq (one signer's ops are causally
/// ordered by seq), then hash. An op's rank is above the ranks of every admission it causally depends on.
pub(crate) type AKey = (u32, DeviceId, u64, Hash);

/// One stored row of the domain.
pub(crate) struct Rec {
    pub hash: Hash,
    pub op: Op,
    pub state: State,
    pub reason: Option<String>,
    pub received_at: i64,
    pub bytes: usize,
}

/// Every op of one domain, loaded once per settle.
pub(crate) struct Ctx {
    pub kind: DomainKind,
    pub domain: DomainId,
    pub team: TeamId,
    /// Sorted by op hash: every iteration over the log is canonical.
    pub recs: Vec<Rec>,
    pub by_hash: HashMap<Hash, usize>,
    pub by_dev_seq: HashMap<(DeviceId, u64), usize>,
    /// Lowest fork seq per device (`team_forks`, local evidence, the one non-op input).
    pub forks: HashMap<DeviceId, u64>,
    /// A share's creator device (`sync_meta share_creator`, set by `open_share` from the applied roster
    /// `ShareCreate`; the second local input besides fork evidence). `None` in a roster or when unset.
    pub creator: Option<DeviceId>,
    /// The roster's active devices with their member and role (`sync_meta share_roster_devices`, written from the
    /// roster by the engine and the Hub: the third local input besides fork evidence and `share_creator`). Only the
    /// self-signed `ShareMemberAdd` of a restored owner or admin device reads it; empty in a roster log and when
    /// the key is missing (the rule then never fires).
    pub roster_devices: HashMap<DeviceId, (MemberId, Role)>,
}

fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let v: Option<Vec<u8>> = conn
        .query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    v.map(|b| String::from_utf8(b).map_err(|_| anyhow!("sync_meta {key} is not text")))
        .transpose()
}

/// `[[device, member_hex16, role], ...]`; an entry that does not parse is dropped (fail closed).
pub(crate) fn parse_roster_devices(text: Option<&str>) -> HashMap<DeviceId, (MemberId, Role)> {
    let mut out = HashMap::new();
    let Some(Ok(rows)) = text.map(serde_json::from_str::<Vec<(String, String, String)>>) else {
        return out;
    };
    for (d, m, r) in rows {
        if let (Ok(m), Some(r)) = (DomainId::parse(&m), Role::parse(&r)) {
            out.insert(d, (m, r));
        }
    }
    out
}

impl Ctx {
    /// `only`: load just these rows (plus every Team op) instead of the whole log (incremental path).
    pub fn load(
        conn: &Connection,
        kind: DomainKind,
        domain: DomainId,
        only: Option<&[Hash]>,
    ) -> Result<Ctx> {
        let team = if kind == DomainKind::Roster {
            domain
        } else {
            match meta(conn, "team")? {
                Some(t) => DomainId::parse(&t).map_err(|e| anyhow!("sync_meta team: {e}"))?,
                None => domain,
            }
        };
        let mut stmt = conn.prepare(
            "SELECT op_hash, canonical, signature, state, reason, received_at FROM sync_ops
             WHERE kind <> 'UnknownAuthor' ORDER BY op_hash",
        )?;
        let wanted: Option<HashSet<Hash>> = only.map(|o| o.iter().copied().collect());
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut recs = Vec::new();
        for row in rows {
            let (hash, canonical, sig, state, reason, received_at) = row?;
            let hash: Hash = hash.try_into().map_err(|_| anyhow!("stored hash length"))?;
            let sig: [u8; 64] = sig
                .try_into()
                .map_err(|_| anyhow!("stored signature length"))?;
            let bytes = canonical.len();
            let op = Op::from_canonical(&canonical, sig)?;
            if let Some(w) = &wanted {
                let is_team = matches!(op.body, OpBody::Team(_));
                if !is_team && !w.contains(&hash) {
                    continue;
                }
            }
            recs.push(Rec {
                hash,
                op,
                state: State::parse(&state)?,
                reason,
                received_at,
                bytes,
            });
        }
        let mut forks: HashMap<DeviceId, u64> = HashMap::new();
        let has_forks: bool = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='team_forks'",
            [],
            |r| r.get::<_, i64>(0),
        )? > 0;
        if has_forks {
            let mut s =
                conn.prepare("SELECT device_id, MIN(seq) FROM team_forks GROUP BY device_id")?;
            for row in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (d, s) = row?;
                forks.insert(d, s.max(0) as u64);
            }
        }
        let by_hash = recs.iter().enumerate().map(|(i, r)| (r.hash, i)).collect();
        let by_dev_seq = recs
            .iter()
            .enumerate()
            .map(|(i, r)| ((r.op.device_id.clone(), r.op.seq), i))
            .collect();
        Ok(Ctx {
            kind,
            domain,
            team,
            recs,
            by_hash,
            by_dev_seq,
            forks,
            creator: if kind == DomainKind::Share {
                meta(conn, "share_creator")?
            } else {
                None
            },
            roster_devices: if kind == DomainKind::Share {
                parse_roster_devices(meta(conn, "share_roster_devices")?.as_deref())
            } else {
                HashMap::new()
            },
        })
    }

    pub fn rec(&self, h: &Hash) -> Option<&Rec> {
        self.by_hash.get(h).map(|&i| &self.recs[i])
    }

    pub fn has(&self, h: &Hash) -> bool {
        self.by_hash.contains_key(h)
    }

    pub fn at(&self, device: &DeviceId, seq: u64) -> Option<&Rec> {
        self.by_dev_seq
            .get(&(device.clone(), seq))
            .map(|&i| &self.recs[i])
    }
}

pub(crate) fn team_op(r: &Rec) -> Option<&TeamOp> {
    match &r.op.body {
        OpBody::Team(t) => Some(t),
        _ => None,
    }
}

/// Team ops that are not authority ops: `HostPin` is share content (role check, then review tier).
pub(crate) fn is_authority(r: &Rec) -> bool {
    matches!(team_op(r), Some(t) if !matches!(t, TeamOp::HostPin { .. }))
}

#[derive(Clone, Debug)]
pub(crate) struct GInfo {
    pub role: Role,
    pub chain: u32,
    #[allow(dead_code)]
    pub member: MemberId,
    /// The grant this one hangs off (the signer's, or the registrar's for a recovery device).
    pub base: Option<(Hash, DeviceId)>,
    /// Admission order key of this grant (see [`AKey`]).
    pub akey: AKey,
}

#[derive(Clone, Debug)]
pub(crate) struct Epoch {
    pub from_seq: u64,
    pub role: Role,
    pub grant: Hash,
}

#[derive(Clone, Debug)]
pub(crate) struct DevInfo {
    pub device: DeviceId,
    pub member: MemberId,
    pub public: DevicePublic,
    pub name: String,
    /// Sorted by `from_seq`; among equal ones the last wins.
    pub epochs: Vec<Epoch>,
    pub added_op: Hash,
    pub first_chain: u32,
    pub relay: bool,
    pub recovery: bool,
    pub via_recovery: bool,
    /// For a recovery device: the device that registered it. For a device it added: the recovery device.
    #[allow(dead_code)]
    pub registrar: Option<DeviceId>,
}

impl DevInfo {
    pub fn role_at(&self, q: u64) -> Option<Role> {
        self.epochs
            .iter()
            .rev()
            .find(|e| e.from_seq <= q)
            .map(|e| e.role)
    }

    pub fn role_now(&self) -> Option<Role> {
        self.epochs.last().map(|e| e.role)
    }

    /// Addition order inside a member: recovery lineage is junior to everything else.
    pub fn seniority(&self) -> (u8, u32) {
        ((self.recovery || self.via_recovery) as u8, self.first_chain)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CutRec {
    pub op: Hash,
    pub signer: DeviceId,
    pub device: DeviceId,
    pub last_seq: u64,
    pub void_recovery: bool,
    pub implicit: bool,
    /// The target's newest grant the signer saw (dominance of a cut over later grants); implicit cuts have none.
    pub role_basis: Option<GrantRef>,
}

/// One device a removal cuts, with the facts the rules judge it by.
#[derive(Clone, Debug)]
pub(crate) struct CutEntry {
    pub device: DeviceId,
    pub last_seq: u64,
    pub last_hash: Hash,
    pub void_recovery: bool,
    pub target_basis: Option<GrantRef>,
    pub target_role_basis: GrantRef,
    pub listed: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct InviteInfo {
    pub op: Hash,
    pub approver: Approver,
    pub role: Role,
    pub spaces: Vec<ShareId>,
    pub for_member: Option<MemberId>,
    pub expiry: i64,
    pub ssh_pub: [u8; 32],
    pub label: String,
    pub creator: DeviceId,
    pub used_by: Option<Hash>,
    pub revoked: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SpaceInfo {
    pub share: ShareId,
    pub name: String,
    pub creds: CredsMode,
    pub op: Hash,
}

#[derive(Clone, Debug)]
pub(crate) struct HubInfo {
    pub op: Hash,
    pub generation: u64,
    pub address: String,
    pub ssh_fp: [u8; 32],
    pub relay: DeviceId,
}

#[derive(Clone, Debug)]
pub(crate) struct RecoveryInfo {
    pub op: Hash,
    pub member: MemberId,
    pub device: DeviceId,
    pub registrar: DeviceId,
    pub replaced_by: Option<Hash>,
    pub dead: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct OwnerFold {
    pub op: Hash,
    pub kind: &'static str,
    pub new_owner: MemberId,
    pub owner_seen: String,
    pub state: &'static str,
}

#[derive(Default)]
pub(crate) struct Model {
    pub grants: HashMap<(Hash, DeviceId), GInfo>,
    pub devices: BTreeMap<DeviceId, DevInfo>,
    pub members: BTreeMap<MemberId, Vec<DeviceId>>,
    pub cuts: Vec<CutRec>,
    pub cuts_by_dev: HashMap<DeviceId, Vec<usize>>,
    pub owner_member: Option<MemberId>,
    /// The owner before any majority transfer is applied (a proposal is judged against it, so a transfer
    /// that took effect does not void its own proposals), and the admins other than him at that point.
    pub owner_pre: Option<MemberId>,
    pub pre_other_admins: usize,
    pub k: u8,
    pub min_format: u16,
    pub preset: Option<Preset>,
    pub name: String,
    pub creds: Option<CredsMode>,
    pub spaces: BTreeMap<ShareId, SpaceInfo>,
    pub invites: BTreeMap<InviteId, InviteInfo>,
    pub hubs: Vec<HubInfo>,
    pub recoveries: Vec<RecoveryInfo>,
    pub owner_folds: Vec<OwnerFold>,
    #[allow(dead_code)]
    pub pins: BTreeMap<[u8; 16], ([u8; 32], Hash)>,
    pub exposure: Vec<(Hash, Hash, String, DeviceId)>,
    pub space_allow: Option<Vec<String>>,
    /// Devices added by a recovery device, by that device.
    pub added_by_recovery: HashMap<DeviceId, Vec<DeviceId>>,
    /// Ops of ONE `Propose` group that reached a majority and were not cancelled, per new owner.
    pub transfers_done: Vec<Hash>,
}

impl Model {
    pub fn dev(&self, d: &DeviceId) -> Option<&DevInfo> {
        self.devices.get(d)
    }

    pub fn cuts_of<'a>(&'a self, d: &DeviceId) -> impl Iterator<Item = &'a CutRec> + 'a {
        self.cuts_by_dev
            .get(d)
            .into_iter()
            .flatten()
            .map(move |&i| &self.cuts[i])
    }

    pub fn is_cut(&self, d: &DeviceId) -> bool {
        self.cuts_by_dev.get(d).is_some_and(|v| !v.is_empty())
    }

    /// Active: granted, not the relay, never cut.
    pub fn active(&self, d: &DeviceId) -> bool {
        self.devices.get(d).is_some_and(|i| !i.relay) && !self.is_cut(d)
    }

    pub fn active_devices_of(&self, member: &MemberId) -> Vec<&DevInfo> {
        self.members
            .get(member)
            .into_iter()
            .flatten()
            .filter(|d| self.active(d))
            .filter_map(|d| self.devices.get(d))
            .collect()
    }

    /// The key an admin member was admitted by: its newest admin or owner grant. The owner is the root.
    pub fn admit_key(&self, member: &MemberId) -> Option<AKey> {
        let mut best: Option<AKey> = None;
        for d in self.active_devices_of(member) {
            let Some(e) = d.epochs.last() else { continue };
            if !matches!(e.role, Role::Owner | Role::Admin) {
                continue;
            }
            let k: AKey = if e.role == Role::Owner {
                (0, String::new(), 0, e.grant)
            } else {
                match self.grants.get(&(e.grant, d.device.clone())) {
                    Some(g) => g.akey.clone(),
                    None => (u32::MAX, String::new(), 0, e.grant),
                }
            };
            if best.as_ref().is_none_or(|b| k < *b) {
                best = Some(k);
            }
        }
        best
    }

    /// Active admin or owner members other than `excluding`, optionally only those admitted before `before`
    /// (so concurrent admin adds are ordered, never counted by each other).
    pub fn admin_members(&self, excluding: Option<&MemberId>, before: Option<&AKey>) -> usize {
        self.members
            .keys()
            .filter(|m| Some(*m) != excluding)
            .filter_map(|m| self.admit_key(m))
            .filter(|k| before.is_none_or(|b| k < b))
            .count()
    }

    /// `k_eff = min(k, active admin or owner members other than the one the op concerns)`.
    pub fn k_eff(&self, concerning: Option<&MemberId>, before: Option<&AKey>) -> u8 {
        (self.k as usize).min(self.admin_members(concerning, before)) as u8
    }

    pub fn member_role(&self, member: &MemberId) -> Option<Role> {
        self.active_devices_of(member)
            .iter()
            .filter_map(|d| d.role_now())
            .max_by_key(|r| role_rank(*r))
    }

    pub fn tip_hub(&self) -> Option<&HubInfo> {
        self.hubs.iter().max_by_key(|h| (h.generation, h.op))
    }
}

pub(crate) fn role_rank(r: Role) -> u8 {
    match r {
        Role::Owner => 4,
        Role::Admin => 3,
        Role::Writer => 2,
        Role::Reader => 1,
        Role::Relay => 0,
    }
}

pub(crate) fn is_admin_role(r: Role) -> bool {
    matches!(r, Role::Owner | Role::Admin)
}

struct GDef {
    op: Hash,
    device: DeviceId,
    role: Role,
    base: Option<(Hash, DeviceId)>,
    add: u32,
    fixed: Option<u32>,
    member: MemberId,
    /// A device-creating definition carries the device; a role change does not.
    public: Option<(DevicePublic, String)>,
    from_seq: u64,
    recovery: bool,
    via_recovery: bool,
    registrar: Option<DeviceId>,
}

const NO_MEMBER: MemberId = DomainId([0u8; 8]);

fn gref(g: &GrantRef) -> (Hash, DeviceId) {
    (g.op, g.device.clone())
}

fn collect_defs(ctx: &Ctx, r: &Rec, t: &TeamOp, out: &mut Vec<GDef>) {
    let signer = &r.op.device_id;
    match t {
        TeamOp::TeamCreate { owner, relay, .. } => {
            out.push(GDef {
                op: r.hash,
                device: owner.device.device_id(),
                role: Role::Owner,
                base: None,
                add: 0,
                fixed: Some(1),
                member: owner.member,
                public: Some((owner.device.clone(), owner.name.clone())),
                from_seq: 1,
                recovery: false,
                via_recovery: false,
                registrar: None,
            });
            out.push(relay_def(r.hash, relay));
        }
        TeamOp::ShareCreate { relay, creator, .. } if ctx.kind == DomainKind::Share => {
            out.push(GDef {
                op: r.hash,
                device: creator.device.device_id(),
                role: Role::Admin,
                base: None,
                add: 0,
                fixed: Some(1),
                member: creator.member,
                public: Some((creator.device.clone(), creator.name.clone())),
                from_seq: 1,
                recovery: false,
                via_recovery: false,
                registrar: None,
            });
            out.push(relay_def(r.hash, relay));
        }
        TeamOp::MemberAdd {
            member,
            device,
            name,
            role,
            basis,
            ..
        } => out.push(GDef {
            op: r.hash,
            device: device.device_id(),
            role: *role,
            base: Some(gref(basis)),
            add: 1,
            fixed: None,
            member: *member,
            public: Some((device.clone(), name.clone())),
            from_seq: 1,
            recovery: false,
            via_recovery: false,
            registrar: None,
        }),
        TeamOp::MemberDeviceAdd {
            member,
            device,
            name,
            via_recovery,
            basis,
        } => out.push(GDef {
            op: r.hash,
            device: device.device_id(),
            // The role is the role of the grant the signer relied on; a recovery device never passes an admin
            // or owner role on (it is restored by `build` only when no other admin exists).
            role: Role::Writer, // fixed up in `build` from the basis grant
            base: Some(gref(basis)),
            add: if *via_recovery { 2 } else { 1 },
            fixed: None,
            member: *member,
            public: Some((device.clone(), name.clone())),
            from_seq: 1,
            recovery: false,
            via_recovery: *via_recovery,
            registrar: via_recovery.then(|| signer.clone()),
        }),
        TeamOp::ShareMemberAdd { members, basis, .. } => {
            // a restored device adding itself (Q8) is strictly junior to the member's other devices
            let self_add = ctx.kind == DomainKind::Share
                && members.len() == 1
                && members[0].device.device_id() == *signer;
            for m in members {
                out.push(GDef {
                    op: r.hash,
                    device: m.device.device_id(),
                    role: m.role,
                    base: Some(gref(basis)),
                    add: if self_add { 2 } else { 1 },
                    fixed: None,
                    member: m.member,
                    public: Some((m.device.clone(), m.name.clone())),
                    from_seq: 1,
                    recovery: false,
                    via_recovery: false,
                    registrar: None,
                });
            }
        }
        TeamOp::MemberRoleSet {
            member,
            role,
            devices,
            basis,
            ..
        } => {
            for b in devices {
                out.push(GDef {
                    op: r.hash,
                    device: b.device.clone(),
                    role: *role,
                    base: Some(gref(basis)),
                    add: 1,
                    fixed: None,
                    member: *member,
                    public: None,
                    from_seq: b.effective_after_seq.saturating_add(1),
                    recovery: false,
                    via_recovery: false,
                    registrar: None,
                });
            }
        }
        TeamOp::MemberRecoveryRegister {
            member,
            recovery,
            basis,
            ..
        } => out.push(recovery_def(r, *member, recovery, basis)),
        TeamOp::MemberRecoveryReplace {
            member,
            recovery: Some(recovery),
            basis,
            ..
        } => {
            // `basis` names the grant being replaced; the new device hangs off the same chain position.
            out.push(recovery_def(r, *member, recovery, basis));
        }
        TeamOp::HubKey { relay, .. } => out.push(relay_def(r.hash, relay)),
        _ => {}
    }
}

fn relay_def(op: Hash, relay: &DevicePublic) -> GDef {
    GDef {
        op,
        device: relay.device_id(),
        role: Role::Relay,
        base: None,
        add: 0,
        fixed: Some(0),
        member: NO_MEMBER,
        public: Some((relay.clone(), "relay".to_string())),
        from_seq: 1,
        recovery: false,
        via_recovery: false,
        registrar: None,
    }
}

fn recovery_def(r: &Rec, member: MemberId, recovery: &DevicePublic, basis: &GrantRef) -> GDef {
    GDef {
        op: r.hash,
        device: recovery.device_id(),
        role: Role::Writer,
        base: Some(gref(basis)),
        add: 1,
        fixed: None,
        member,
        public: Some((recovery.clone(), "recovery".to_string())),
        from_seq: 1,
        recovery: true,
        via_recovery: false,
        registrar: Some(r.op.device_id.clone()),
    }
}

/// Which cuts a removal op makes, device by device (design 4.3 and the plan's carrier rule): an op naming
/// the signer's OWN member cuts exactly the devices it lists (a device cut, a sibling cut, a recovery cut);
/// an op naming another member cuts the whole member, listed devices at their `last_seq`, every other
/// device at 0. An empty list always means the whole member at 0.
pub(crate) fn cut_entries(
    m: &Model,
    signer: &DeviceId,
    member: &MemberId,
    cuts: &[Cut],
) -> std::result::Result<Vec<CutEntry>, &'static str> {
    let own = m.devices.get(signer).map(|d| d.member) == Some(*member);
    let member_devs: Vec<DeviceId> = m
        .members
        .get(member)
        .map(|v| {
            v.iter()
                .filter(|d| m.devices.get(*d).is_some_and(|i| !i.relay))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if member_devs.is_empty() {
        return Err("no-such-member");
    }
    let mut out: Vec<CutEntry> = Vec::new();
    let mut seen: HashSet<&DeviceId> = HashSet::new();
    for c in cuts {
        if !member_devs.contains(&c.device) || !seen.insert(&c.device) {
            return Err("cut-device");
        }
        out.push(CutEntry {
            device: c.device.clone(),
            last_seq: c.last_seq,
            last_hash: c.last_hash,
            void_recovery: c.void_recovery,
            target_basis: c.target_basis.clone(),
            target_role_basis: c.target_role_basis.clone(),
            listed: true,
        });
    }
    // design 4.3 rule (d): a cut that lists ONLY recovery devices or devices a recovery added (by an admin, the owner
    // or a sibling) cuts exactly those, never the rest of the member
    let only_recovery = !cuts.is_empty()
        && cuts.iter().all(|c| {
            m.devices
                .get(&c.device)
                .is_some_and(|i| i.recovery || i.via_recovery)
        });
    if (!own && !only_recovery) || cuts.is_empty() {
        for d in &member_devs {
            if seen.contains(d) {
                continue;
            }
            let info = &m.devices[d];
            let Some(e) = info.epochs.last() else {
                continue;
            };
            let g = GrantRef {
                op: e.grant,
                device: d.clone(),
            };
            out.push(CutEntry {
                device: d.clone(),
                last_seq: 0,
                last_hash: [0u8; 32],
                void_recovery: false,
                target_basis: is_admin_role(e.role).then(|| g.clone()),
                target_role_basis: g,
                listed: false,
            });
        }
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    Ok(out)
}

/// The signer's grant of an op whose `basis` names it, for ranking (`None` when it is not a grant of `d`).
pub(crate) fn grant_of<'a>(m: &'a Model, g: &GrantRef) -> Option<&'a GInfo> {
    m.grants.get(&(g.op, g.device.clone()))
}

/// Build the model from the set of valid authority ops.
pub(crate) fn build(ctx: &Ctx, valid: &HashSet<Hash>) -> Model {
    let mut m = Model {
        k: 1,
        ..Default::default()
    };
    // A. grant definitions and their chain lengths
    let mut defs: Vec<GDef> = Vec::new();
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        if let Some(t) = team_op(r) {
            collect_defs(ctx, r, t, &mut defs);
        }
    }
    let idx: HashMap<(Hash, DeviceId), usize> = defs
        .iter()
        .enumerate()
        .map(|(i, d)| ((d.op, d.device.clone()), i))
        .collect();
    let mut chain: Vec<Option<u32>> = defs.iter().map(|d| d.fixed).collect();
    loop {
        let mut changed = false;
        for i in 0..defs.len() {
            if chain[i].is_some() {
                continue;
            }
            let Some(b) = &defs[i].base else { continue };
            // A role change or device add based on a grant that does not exist is dropped.
            let Some(&bi) = idx.get(b) else { continue };
            if let Some(c) = chain[bi] {
                chain[i] = Some(c + defs[i].add);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // A device add by a recovery device or a sibling copies the role of the grant it relied on.
    for i in 0..defs.len() {
        if defs[i].public.is_some() && defs[i].base.is_some() && !defs[i].recovery {
            if let (Some(b), Some(_)) = (&defs[i].base, chain[i]) {
                if let Some(&bi) = idx.get(b) {
                    let basis_role = defs[bi].role;
                    if matches!(r_kind(ctx, &defs[i]), Kind::DeviceAdd) {
                        defs[i].role = basis_role;
                    }
                }
            }
        }
    }
    for (i, d) in defs.iter().enumerate() {
        let Some(c) = chain[i] else { continue };
        m.grants.insert(
            (d.op, d.device.clone()),
            GInfo {
                role: d.role,
                chain: c,
                member: d.member,
                base: d.base.clone(),
                akey: ctx.rec(&d.op).map_or((c, String::new(), 0, d.op), |r| {
                    (c, r.op.device_id.clone(), r.op.seq, d.op)
                }),
            },
        );
    }
    // devices: the best definition of a device wins (senior adder, then hash)
    let mut order: Vec<usize> = (0..defs.len())
        .filter(|&i| chain[i].is_some() && defs[i].public.is_some())
        .collect();
    order.sort_by_key(|&i| (chain[i].unwrap_or(u32::MAX), defs[i].op));
    for &i in &order {
        let d = &defs[i];
        if m.devices.contains_key(&d.device) {
            continue;
        }
        let (public, name) = d.public.clone().expect("filtered");
        m.devices.insert(
            d.device.clone(),
            DevInfo {
                device: d.device.clone(),
                member: d.member,
                public,
                name,
                epochs: vec![Epoch {
                    from_seq: 1,
                    role: d.role,
                    grant: d.op,
                }],
                added_op: d.op,
                first_chain: chain[i].unwrap_or(0),
                relay: d.role == Role::Relay,
                recovery: d.recovery,
                via_recovery: d.via_recovery,
                registrar: d.registrar.clone(),
            },
        );
        if d.role != Role::Relay {
            m.members
                .entry(d.member)
                .or_default()
                .push(d.device.clone());
        }
        if d.via_recovery {
            if let Some(rd) = &d.registrar {
                m.added_by_recovery
                    .entry(rd.clone())
                    .or_default()
                    .push(d.device.clone());
            }
        }
    }
    // role changes: (from_seq, senior signer last so it wins, hash)
    let mut changes: Vec<usize> = (0..defs.len())
        .filter(|&i| chain[i].is_some() && defs[i].public.is_none())
        .collect();
    changes.sort_by_key(|&i| {
        (
            defs[i].from_seq,
            std::cmp::Reverse(chain[i].unwrap_or(u32::MAX)),
            defs[i].op,
        )
    });
    for i in changes {
        let d = &defs[i];
        if let Some(info) = m.devices.get_mut(&d.device) {
            info.epochs.push(Epoch {
                from_seq: d.from_seq,
                role: d.role,
                grant: d.op,
            });
        }
    }
    for info in m.devices.values_mut() {
        info.epochs.sort_by_key(|e| e.from_seq);
    }
    // the team facts that need no log order
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        if let Some(TeamOp::TeamCreate {
            name,
            preset,
            k,
            min_format,
            owner,
            relay,
            hub,
            ..
        }) = team_op(r)
        {
            m.name = name.clone();
            m.preset = Some(*preset);
            m.k = *k;
            m.min_format = *min_format;
            m.owner_member = Some(owner.member);
            m.hubs.push(HubInfo {
                op: r.hash,
                generation: hub.generation,
                address: hub.address.clone(),
                ssh_fp: hub.ssh_fp,
                relay: relay.device_id(),
            });
        }
    }
    // B. explicit cuts
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        let (member, cuts) = match team_op(r) {
            Some(TeamOp::MemberRemove { member, cuts, .. })
            | Some(TeamOp::ShareMemberRemove { member, cuts, .. }) => (member, cuts),
            _ => continue,
        };
        let Ok(entries) = cut_entries(&m, &r.op.device_id, member, cuts) else {
            continue;
        };
        for e in entries {
            push_cut(
                &mut m,
                CutRec {
                    op: r.hash,
                    signer: r.op.device_id.clone(),
                    device: e.device,
                    last_seq: e.last_seq,
                    void_recovery: e.void_recovery,
                    implicit: false,
                    role_basis: Some(e.target_role_basis.clone()),
                },
            );
        }
    }
    // F-early. recoveries (needed by the implicit cuts)
    // Registrations first, then replaces: `ctx.recs` is ordered by hash, so a replace may be met before the
    // registration it names. A replace can name the product of another replace, so repeat until none moves.
    let mut replaces = Vec::new();
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        match team_op(r) {
            Some(TeamOp::MemberRecoveryRegister {
                member, recovery, ..
            }) => m.recoveries.push(RecoveryInfo {
                op: r.hash,
                member: *member,
                device: recovery.device_id(),
                registrar: r.op.device_id.clone(),
                replaced_by: None,
                dead: false,
            }),
            Some(TeamOp::MemberRecoveryReplace { .. }) => replaces.push(r),
            _ => {}
        }
    }
    loop {
        let before = replaces.len();
        replaces.retain(|r| {
            let Some(TeamOp::MemberRecoveryReplace {
                member,
                recovery,
                basis,
                ..
            }) = team_op(r)
            else {
                return false;
            };
            let Some(old) = m
                .recoveries
                .iter_mut()
                .find(|x| x.op == basis.op && x.device == basis.device)
            else {
                return true;
            };
            old.replaced_by = Some(r.hash);
            let last = if r.op.device_id == old.device {
                r.op.seq
            } else {
                0
            };
            let old_dev = old.device.clone();
            push_cut(
                &mut m,
                CutRec {
                    op: r.hash,
                    signer: r.op.device_id.clone(),
                    device: old_dev,
                    last_seq: last,
                    void_recovery: false,
                    implicit: true,
                    role_basis: None,
                },
            );
            if let Some(rec) = recovery {
                m.recoveries.push(RecoveryInfo {
                    op: r.hash,
                    member: *member,
                    device: rec.device_id(),
                    registrar: r.op.device_id.clone(),
                    replaced_by: None,
                    dead: false,
                });
            }
            false
        });
        if replaces.len() == before {
            break;
        }
    }
    // C. a cut of a registrar kills the recovery device it registered and the devices that one added
    // (unless the cut is the recovery device's own, or the cut keeps the recovery).
    let mut guard = 0;
    loop {
        guard += 1;
        let mut added = Vec::new();
        for ri in 0..m.recoveries.len() {
            let rec = m.recoveries[ri].clone();
            if rec.dead {
                continue;
            }
            let killed = m
                .cuts_of(&rec.registrar)
                .any(|c| c.void_recovery && !c.implicit && c.signer != rec.device);
            if killed {
                added.push(ri);
            }
        }
        if added.is_empty() || guard > 32 {
            break;
        }
        for ri in added {
            m.recoveries[ri].dead = true;
            let rec = m.recoveries[ri].clone();
            let mut victims = vec![rec.device.clone()];
            if let Some(v) = m.added_by_recovery.get(&rec.device) {
                victims.extend(v.iter().cloned());
            }
            for v in victims {
                if !m.cuts_of(&v).any(|c| c.op == rec.op && c.implicit) {
                    push_cut(
                        &mut m,
                        CutRec {
                            op: rec.op,
                            signer: rec.registrar.clone(),
                            device: v,
                            last_seq: 0,
                            void_recovery: false,
                            implicit: true,
                            role_basis: None,
                        },
                    );
                }
            }
        }
    }
    // E. a recovery device of an admin or owner member holds writer level, restored at once only when no
    // other admin or owner member exists.
    let device_ids: Vec<DeviceId> = m.devices.keys().cloned().collect();
    for d in device_ids {
        let (member, grant_op, via) = {
            let i = &m.devices[&d];
            (i.member, i.added_op, i.via_recovery)
        };
        if !via {
            continue;
        }
        // role of the registrar's grant (the op's basis)
        let basis_role = defs
            .iter()
            .find(|x| x.op == grant_op && x.device == d)
            .and_then(|x| x.base.clone())
            .and_then(|b| m.grants.get(&b).map(|g| g.role));
        let Some(br) = basis_role else { continue };
        // design 4.3 (3): writer level at once; the admin or owner role stays Held until the others confirm
        // (the confirm op is Stage 3), restored only when no other admin exists.
        let role = if is_admin_role(br) && m.admin_members(Some(&member), None) > 0 {
            Role::Writer
        } else {
            br
        };
        if let Some(info) = m.devices.get_mut(&d) {
            info.epochs[0].role = role;
        }
        if let Some(g) = m.grants.get_mut(&(grant_op, d.clone())) {
            g.role = role;
        }
    }
    // D. owner transfers (they need the active admin set)
    fold_owner(ctx, valid, &mut m);
    // F. folds that need no more than the grants
    fold_misc(ctx, valid, &mut m);
    m
}

enum Kind {
    DeviceAdd,
    Other,
}

fn r_kind(ctx: &Ctx, d: &GDef) -> Kind {
    match ctx.rec(&d.op).and_then(team_op) {
        Some(TeamOp::MemberDeviceAdd { .. }) => Kind::DeviceAdd,
        _ => Kind::Other,
    }
}

pub(crate) fn push_cut(m: &mut Model, c: CutRec) {
    let i = m.cuts.len();
    m.cuts_by_dev.entry(c.device.clone()).or_default().push(i);
    m.cuts.push(c);
}

/// Key of an op for "which of two concurrent ops wins": the grant rank of its signer, then the hash.
pub(crate) fn op_key(m: &Model, r: &Rec, basis: Option<&GrantRef>) -> Key {
    let chain = basis
        .and_then(|b| grant_of(m, b))
        .map_or(u32::MAX, |g| g.chain);
    (chain, r.hash)
}

fn fold_owner(ctx: &Ctx, valid: &HashSet<Hash>, m: &mut Model) {
    // Direct transfers, signed by an owner device.
    let mut direct: Vec<(Hash, DeviceId, u64, MemberId)> = Vec::new();
    let mut proposes: Vec<(Hash, DeviceId, MemberId, Vec<SeqSeen>)> = Vec::new();
    let mut confirms: Vec<(Hash, DeviceId, Hash)> = Vec::new();
    let mut cancels: Vec<(Hash, DeviceId, u64, Hash)> = Vec::new();
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        match team_op(r) {
            Some(TeamOp::OwnerTransfer { new_owner, .. }) => {
                direct.push((r.hash, r.op.device_id.clone(), r.op.seq, *new_owner))
            }
            Some(TeamOp::OwnerTransferPropose {
                new_owner,
                owner_seen,
                ..
            }) => proposes.push((
                r.hash,
                r.op.device_id.clone(),
                *new_owner,
                owner_seen.clone(),
            )),
            Some(TeamOp::OwnerTransferConfirm { propose, .. }) => {
                confirms.push((r.hash, r.op.device_id.clone(), *propose))
            }
            Some(TeamOp::OwnerTransferCancel { propose }) => {
                cancels.push((r.hash, r.op.device_id.clone(), r.op.seq, *propose))
            }
            _ => {}
        }
    }
    for (h, dev, seq, new_owner) in &direct {
        apply_transfer(m, *new_owner, &[(dev.clone(), *seq)], *h);
        m.owner_folds.push(OwnerFold {
            op: *h,
            kind: "transfer",
            new_owner: *new_owner,
            owner_seen: String::new(),
            state: "done",
        });
    }
    m.owner_pre = m.owner_member;
    m.pre_other_admins = admin_members_not_owner(m, m.owner_member.as_ref());
    // Majority path: a propose is killed by a cancel from an owner device named in its `owner_seen`
    // whose seq is above what the propose saw.
    let mut live: Vec<(Hash, DeviceId, MemberId, Vec<SeqSeen>)> = Vec::new();
    for p in &proposes {
        let killed = cancels.iter().any(|(_, cdev, cseq, target)| {
            // names this propose, or any propose of the same new owner the canceller was an owner device of
            let named = ctx.rec(target).and_then(team_op).and_then(|t| match t {
                TeamOp::OwnerTransferPropose { new_owner, .. } => Some(*new_owner),
                _ => None,
            });
            named == Some(p.2) && p.3.iter().any(|s| &s.device == cdev && *cseq > s.seq)
        });
        m.owner_folds.push(OwnerFold {
            op: p.0,
            kind: "propose",
            new_owner: p.2,
            owner_seen: p
                .3
                .iter()
                .map(|s| format!("{}:{}", s.device, s.seq))
                .collect::<Vec<_>>()
                .join(","),
            state: if killed { "cancelled" } else { "open" },
        });
        if !killed {
            live.push(p.clone());
        }
    }
    let others = m.pre_other_admins;
    if others >= 2 {
        let need = others / 2 + 1;
        #[allow(clippy::type_complexity)]
        let mut by_owner: BTreeMap<
            MemberId,
            Vec<&(Hash, DeviceId, MemberId, Vec<SeqSeen>)>,
        > = BTreeMap::new();
        for p in &live {
            by_owner.entry(p.2).or_default().push(p);
        }
        for (new_owner, ps) in by_owner {
            let proposers: HashSet<MemberId> = ps
                .iter()
                .filter_map(|p| m.devices.get(&p.1).map(|d| d.member))
                .collect();
            if proposers.len() < need {
                continue;
            }
            let live_hashes: HashSet<Hash> = ps.iter().map(|p| p.0).collect();
            let confirmers: HashSet<MemberId> = confirms
                .iter()
                .filter(|(_, _, target)| live_hashes.contains(target))
                .filter_map(|(_, dev, _)| m.devices.get(dev).map(|d| d.member))
                .collect();
            if confirmers.len() < need {
                continue;
            }
            let mut seen: Vec<(DeviceId, u64)> = Vec::new();
            for p in &ps {
                for s in &p.3 {
                    if !seen.iter().any(|(d, _)| d == &s.device) {
                        seen.push((s.device.clone(), s.seq));
                    }
                }
            }
            let first = ps.iter().map(|p| p.0).min().unwrap_or([0; 32]);
            apply_transfer(m, new_owner, &seen, first);
            m.transfers_done.push(first);
            for f in m.owner_folds.iter_mut() {
                if live_hashes.contains(&f.op) {
                    f.state = "done";
                }
            }
        }
    }
    for (h, dev, seq, target) in &cancels {
        let _ = (dev, seq);
        m.owner_folds.push(OwnerFold {
            op: *h,
            kind: "cancel",
            new_owner: ctx
                .rec(target)
                .and_then(team_op)
                .and_then(|t| match t {
                    TeamOp::OwnerTransferPropose { new_owner, .. } => Some(*new_owner),
                    _ => None,
                })
                .unwrap_or(NO_MEMBER),
            owner_seen: String::new(),
            state: "done",
        });
    }
    for (h, _, target) in &confirms {
        m.owner_folds.push(OwnerFold {
            op: *h,
            kind: "confirm",
            new_owner: NO_MEMBER,
            owner_seen: hex::encode(target),
            state: "open",
        });
    }
}

fn admin_members_not_owner(m: &Model, owner: Option<&MemberId>) -> usize {
    m.members
        .keys()
        .filter(|mm| Some(*mm) != owner)
        .filter(|mm| m.member_role(mm) == Some(Role::Admin))
        .count()
}

/// The old owner member's devices become admins (the signer after its own seq, the others at once), the
/// new owner member's devices become owners.
fn apply_transfer(m: &mut Model, new_owner: MemberId, seen: &[(DeviceId, u64)], op: Hash) {
    let Some(old) = m.owner_member else { return };
    if old == new_owner {
        return;
    }
    let old_devs: Vec<DeviceId> = m.members.get(&old).cloned().unwrap_or_default();
    for d in old_devs {
        let from = seen
            .iter()
            .find(|(x, _)| x == &d)
            .map_or(1, |(_, s)| s.saturating_add(1));
        if let Some(info) = m.devices.get_mut(&d) {
            if info.role_now() == Some(Role::Owner) {
                info.epochs.push(Epoch {
                    from_seq: from,
                    role: Role::Admin,
                    grant: op,
                });
                info.epochs.sort_by_key(|e| e.from_seq);
                m.grants.insert(
                    (op, d.clone()),
                    GInfo {
                        role: Role::Admin,
                        chain: 2,
                        member: old,
                        base: None,
                        akey: (2, String::new(), 0, op),
                    },
                );
            }
        }
    }
    let new_devs: Vec<DeviceId> = m.members.get(&new_owner).cloned().unwrap_or_default();
    for d in new_devs {
        if m.is_cut(&d) {
            continue;
        }
        if let Some(info) = m.devices.get_mut(&d) {
            if info.recovery || info.via_recovery {
                continue;
            }
            // a device that was an owner before (a deposition reverted, a transfer back) is promoted AFTER its
            // demotion epoch; sorting by `from_seq` alone would leave the demotion as the last word
            let from = if info.epochs.iter().any(|e| e.role == Role::Owner) {
                info.epochs.iter().map(|e| e.from_seq).max().unwrap_or(0) + 1
            } else {
                1
            };
            info.epochs.push(Epoch {
                from_seq: from,
                role: Role::Owner,
                grant: op,
            });
            info.epochs.sort_by_key(|e| e.from_seq);
            m.grants.insert(
                (op, d.clone()),
                GInfo {
                    role: Role::Owner,
                    chain: 1,
                    member: new_owner,
                    base: None,
                    akey: (0, String::new(), 0, op),
                },
            );
        }
    }
    m.owner_member = Some(new_owner);
}

/// Policy by `(signer rank, signer device, higher seq first, hash)`: a senior signer wins across devices, a
/// later op wins inside one device.
fn policy_key(
    m: &Model,
    r: &Rec,
    basis: &GrantRef,
) -> (u32, DeviceId, std::cmp::Reverse<u64>, Hash) {
    (
        grant_of(m, basis).map_or(u32::MAX, |g| g.chain),
        r.op.device_id.clone(),
        std::cmp::Reverse(r.op.seq),
        r.hash,
    )
}

fn fold_misc(ctx: &Ctx, valid: &HashSet<Hash>, m: &mut Model) {
    type PKey = (u32, DeviceId, std::cmp::Reverse<u64>, Hash);
    let mut min_format: Option<(PKey, u16)> = None;
    let mut kk: Option<(PKey, u8)> = None;
    let mut allow: Option<(PKey, Vec<String>)> = None;
    let mut inv: BTreeMap<InviteId, (Key, InviteInfo)> = BTreeMap::new();
    let mut revoked: Vec<InviteId> = Vec::new();
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        match team_op(r) {
            Some(TeamOp::TeamPolicySet {
                min_format: mf,
                admin_cosign_k,
                basis,
            }) => {
                let key = policy_key(m, r, basis);
                if let Some(v) = mf {
                    if min_format.as_ref().is_none_or(|(k, _)| key < *k) {
                        min_format = Some((key.clone(), *v));
                    }
                }
                if let Some(v) = admin_cosign_k {
                    if kk.as_ref().is_none_or(|(k, _)| key < *k) {
                        kk = Some((key, *v));
                    }
                }
            }
            Some(TeamOp::SpacePolicySet {
                allow: a, basis, ..
            }) => {
                let key = policy_key(m, r, basis);
                if allow.as_ref().is_none_or(|(k, _)| key < *k) {
                    allow = Some((key, a.clone()));
                }
            }
            Some(TeamOp::ShareCreate {
                share, name, creds, ..
            }) if ctx.kind == DomainKind::Roster => {
                m.spaces.entry(*share).or_insert(SpaceInfo {
                    share: *share,
                    name: name.clone(),
                    creds: *creds,
                    op: r.hash,
                });
            }
            Some(TeamOp::InviteCreate {
                invite,
                approver,
                role,
                spaces,
                for_member,
                expiry,
                ssh_pub,
                label,
                basis,
            }) => {
                let key = op_key(m, r, Some(basis));
                let info = InviteInfo {
                    op: r.hash,
                    approver: approver.clone(),
                    role: *role,
                    spaces: spaces.clone(),
                    for_member: *for_member,
                    expiry: *expiry,
                    ssh_pub: *ssh_pub,
                    label: label.clone(),
                    creator: r.op.device_id.clone(),
                    used_by: None,
                    revoked: false,
                };
                if inv.get(invite).is_none_or(|(k, _)| key < *k) {
                    inv.insert(*invite, (key, info));
                }
            }
            Some(TeamOp::InviteRevoke { invite }) => revoked.push(*invite),
            Some(TeamOp::MemberAdd {
                invite: Some(_), ..
            }) => {}
            Some(TeamOp::HubKey { hub, relay, .. }) => m.hubs.push(HubInfo {
                op: r.hash,
                generation: hub.generation,
                address: hub.address.clone(),
                ssh_fp: hub.ssh_fp,
                relay: relay.device_id(),
            }),
            Some(TeamOp::ExposureAck {
                removal, reason, ..
            }) => m
                .exposure
                .push((r.hash, *removal, reason.clone(), r.op.device_id.clone())),
            _ => {}
        }
    }
    if let Some((_, v)) = min_format {
        m.min_format = v;
    }
    if let Some((_, v)) = kk {
        m.k = v;
    }
    if let Some((_, v)) = allow {
        m.space_allow = Some(v);
    }
    for (id, (_, mut info)) in inv {
        info.revoked = revoked.contains(&id);
        m.invites.insert(id, info);
    }
    // an invite is used by the lowest-hash valid MemberAdd that names it
    let mut used: BTreeMap<InviteId, Hash> = BTreeMap::new();
    for r in &ctx.recs {
        if !valid.contains(&r.hash) {
            continue;
        }
        if let Some(TeamOp::MemberAdd {
            invite: Some(i), ..
        }) = team_op(r)
        {
            used.entry(*i).or_insert(r.hash);
        }
    }
    for (i, h) in used {
        if let Some(info) = m.invites.get_mut(&i) {
            info.used_by = Some(h);
        }
    }
}
