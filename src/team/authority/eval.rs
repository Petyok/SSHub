//! The validity rules: one op against the model built from the valid ops of the previous round (design
//! 4.3, plan 3.3). `Err` carries the verdict: `Void(code)` or `Held`. No clock, no arrival order, no lamport.

use std::collections::HashSet;

use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::ids;
use sshub_sync_proto::team::static_rules;
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::Uid;

use super::model::*;
use super::AuthState;
use crate::sync::domain_gate::{self, DomainKind};

type Res<T> = std::result::Result<T, AuthState>;

fn void<T>(code: &'static str) -> Res<T> {
    Err(AuthState::Void(code))
}

fn held<T>(missing: Hash) -> Res<T> {
    Err(AuthState::Held { missing })
}

/// A hash-shaped stand-in for "the invite with this id has not arrived": never equals a real op hash.
pub(crate) fn invite_missing(id: &InviteId) -> Hash {
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(&id.0);
    h
}

pub(crate) struct Ev<'a> {
    pub ctx: &'a Ctx,
    pub m: &'a Model,
    pub valid: &'a HashSet<Hash>,
    /// Uids some device created (derives from its own op): the creator rule of design 4.2.
    pub created: HashSet<Uid>,
    /// Cuts a valid `RecoveryReject` voids.
    rejected: HashSet<Hash>,
    /// Valid proposals of an owner transfer by hash (for confirm and cancel).
    proposes: HashSet<Hash>,
    /// Proposals a valid `OwnerTransferCancel` voids (it names one; every proposal of the same new owner that
    /// the canceller's seq is above is killed with it).
    cancelled: HashSet<Hash>,
}

impl<'a> Ev<'a> {
    pub fn new(
        ctx: &'a Ctx,
        m: &'a Model,
        valid: &'a HashSet<Hash>,
        created: HashSet<Uid>,
    ) -> Self {
        let mut rejected = HashSet::new();
        let mut proposes = HashSet::new();
        for r in &ctx.recs {
            if !valid.contains(&r.hash) {
                continue;
            }
            match team_op(r) {
                Some(TeamOp::RecoveryReject { cut_hash }) => {
                    rejected.insert(*cut_hash);
                }
                Some(TeamOp::OwnerTransferPropose { .. }) => {
                    proposes.insert(r.hash);
                }
                _ => {}
            }
        }
        let mut cancelled = HashSet::new();
        for c in &ctx.recs {
            let Some(TeamOp::OwnerTransferCancel { propose }) = team_op(c) else {
                continue;
            };
            if !valid.contains(&c.hash) {
                continue;
            }
            let Some(TeamOp::OwnerTransferPropose {
                new_owner: target, ..
            }) = ctx.rec(propose).and_then(team_op)
            else {
                continue;
            };
            for p in &ctx.recs {
                if let Some(TeamOp::OwnerTransferPropose {
                    new_owner,
                    owner_seen,
                    ..
                }) = team_op(p)
                {
                    if new_owner == target
                        && owner_seen
                            .iter()
                            .any(|s| s.device == c.op.device_id && c.op.seq > s.seq)
                    {
                        cancelled.insert(p.hash);
                    }
                }
            }
        }
        Ev {
            ctx,
            m,
            valid,
            created,
            rejected,
            proposes,
            cancelled,
        }
    }

    /// The set of uids created by ops of `recs` (full settle). The incremental path adds the rest from SQL.
    pub fn created_in(ctx: &Ctx) -> HashSet<Uid> {
        let mut out = HashSet::new();
        for r in &ctx.recs {
            if let Some(uid) = upsert_uid(&r.op.body) {
                if ids::uid_derives_from(&uid, &r.op.device_id, r.op.seq) {
                    out.insert(uid);
                }
            }
        }
        out
    }

    pub fn verdict(&self, r: &Rec) -> AuthState {
        match self.check(r) {
            Ok(()) => AuthState::Applied,
            Err(s) => s,
        }
    }

    fn check(&self, r: &Rec) -> Res<()> {
        let op = &r.op;
        if op.domain != Some(self.ctx.domain.0) {
            return void("domain");
        }
        if let Some(f) = self.ctx.forks.get(&op.device_id) {
            if op.seq >= *f {
                return void("fork");
            }
        }
        if !domain_gate::allowed(self.ctx.kind, &op.body) {
            return void("domain");
        }
        match team_op(r) {
            Some(t) if !matches!(t, TeamOp::HostPin { .. }) => {
                static_rules::check_op(t).or_else(void)?;
                self.authority(r, t)
            }
            _ => self.content(r),
        }
    }

    // ---- common pieces ------------------------------------------------------------------------------

    fn actor(&self, op: &Op, ignore: Option<&Hash>) -> Res<(&'a DevInfo, Role)> {
        let Some(d) = self.m.dev(&op.device_id) else {
            return void("not-member");
        };
        let Some(role) = d.role_at(op.seq) else {
            return void("not-member");
        };
        if role == Role::Relay {
            return void("relay");
        }
        if self
            .m
            .cuts_of(&op.device_id)
            .any(|c| c.last_seq < op.seq && Some(&c.op) != ignore)
        {
            return void("cut");
        }
        Ok((d, role))
    }

    fn basis(&self, s: &DeviceId, b: &GrantRef) -> Res<&'a GInfo> {
        if !self.ctx.has(&b.op) {
            return held(b.op);
        }
        if &b.device != s {
            return void("bad-basis");
        }
        match self.m.grants.get(&(b.op, s.clone())) {
            Some(g) => Ok(g),
            None => void("bad-basis"),
        }
    }

    fn admin(&self, r: &Rec, basis: &GrantRef) -> Res<(&'a DevInfo, &'a GInfo)> {
        let (d, role) = self.actor(&r.op, None)?;
        if !is_admin_role(role) {
            return void("role");
        }
        let g = self.basis(&r.op.device_id, basis)?;
        if !is_admin_role(g.role) {
            return void("bad-basis");
        }
        Ok((d, g))
    }

    fn share(&self) -> bool {
        self.ctx.kind == DomainKind::Share
    }

    /// A device may be added once: the best `(chain, hash)` of the valid adds wins; caps count only the devices
    /// that rank before this one, so two adds at the cap are ordered, never both counted.
    fn device_unique(&self, r: &Rec, did: &DeviceId, chain: u32, member: &MemberId) -> Res<()> {
        let mine: Key = (chain, r.hash);
        if let Some(info) = self.m.dev(did) {
            if info.added_op != r.hash && (info.first_chain, info.added_op) < mine {
                return void("duplicate-device");
            }
        }
        let before = |d: &&DevInfo| {
            !d.relay
                && d.device != *did
                && !self.m.is_cut(&d.device)
                && (d.first_chain, d.added_op) < mine
        };
        if self.m.devices.values().filter(before).count() >= 256 {
            return void("cap-devices");
        }
        if self
            .m
            .devices
            .values()
            .filter(|d| d.member == *member)
            .filter(before)
            .count()
            >= 4
        {
            return void("cap-member");
        }
        Ok(())
    }

    /// Q8: a device that is not in this share log signs ONE `ShareMemberAdd` naming only itself. Valid only when the
    /// roster lists it as an ACTIVE owner or admin device of member M (a restored device: a held recovery device is a
    /// writer and never listed so), M is an active admin of this share through another device, and the added role is
    /// that share admin role. `basis` names that other device's grant; the new grant is strictly junior to it.
    fn self_add(
        &self,
        r: &Rec,
        members: &[ShareMember],
        rotate: bool,
        basis: &GrantRef,
    ) -> Res<()> {
        let op = &r.op;
        if rotate {
            return void("creds-later");
        }
        let [m] = members else {
            return void("not-member");
        };
        let did = m.device.device_id();
        let listed = self.ctx.roster_devices.get(&op.device_id);
        let ok_roster = did == op.device_id
            && listed
                .is_some_and(|(lm, lr)| *lm == m.member && matches!(lr, Role::Owner | Role::Admin));
        if !ok_roster || m.role != Role::Admin || self.m.member_role(&m.member) != Some(Role::Admin)
        {
            return void("not-member");
        }
        if !self.ctx.has(&basis.op) {
            return held(basis.op);
        }
        let Some(g) = self.m.grants.get(&(basis.op, basis.device.clone())) else {
            return void("bad-basis");
        };
        if basis.device == op.device_id
            || g.member != m.member
            || g.role != Role::Admin
            || !self.m.active(&basis.device)
        {
            return void("bad-basis");
        }
        self.device_unique(r, &did, g.chain + 2, &m.member)
    }

    fn invite_ok(
        &self,
        r: &Rec,
        id: &InviteId,
        role: Role,
        spaces: &[ShareId],
        actor_role: Role,
    ) -> Res<()> {
        let Some(inv) = self.m.invites.get(id) else {
            let present = self.ctx.recs.iter().any(
                |x| matches!(team_op(x), Some(TeamOp::InviteCreate { invite, .. }) if invite == id),
            );
            return if present {
                void("invite")
            } else {
                held(invite_missing(id))
            };
        };
        if role_rank(role) > role_rank(inv.role) {
            return void("role-above-invite");
        }
        if !spaces.iter().all(|s| inv.spaces.contains(s)) {
            return void("spaces-above-invite");
        }
        if inv.for_member.is_some() {
            return void("invite-for-member");
        }
        if let Approver::Device(d) = &inv.approver {
            if &r.op.device_id != d && actor_role != Role::Owner {
                return void("not-approver");
            }
        }
        if let Some(u) = inv.used_by {
            if u != r.hash && u < r.hash {
                return void("invite-used");
            }
        }
        Ok(())
    }

    // ---- authority ops ------------------------------------------------------------------------------

    fn authority(&self, r: &Rec, t: &TeamOp) -> Res<()> {
        let op = &r.op;
        match t {
            TeamOp::TeamCreate {
                team,
                owner,
                relay,
                k,
                ..
            } => {
                if *team != self.ctx.domain {
                    return void("team-id");
                }
                if owner.device.device_id() != op.device_id {
                    return void("genesis-signer");
                }
                if op.seq != 1 {
                    return void("not-genesis");
                }
                if owner.member != ids::member_id(team, &owner.device.ed25519_pub) {
                    return void("member-id");
                }
                if relay.device_id() == owner.device.device_id() {
                    return void("relay");
                }
                if *k < 1 {
                    return void("k");
                }
                Ok(())
            }
            TeamOp::MemberAdd {
                member,
                device,
                role,
                invite,
                spaces,
                basis,
                ..
            } => {
                let (d, g) = self.admin(r, basis)?;
                let arole = self.actor(op, None)?.1;
                let _ = d;
                if !matches!(role, Role::Admin | Role::Writer | Role::Reader) {
                    return void("role");
                }
                if ids::member_id(&self.ctx.team, &device.ed25519_pub) != *member {
                    return void("member-id");
                }
                let did = device.device_id();
                self.device_unique(r, &did, g.chain + 1, member)?;
                if let Some(i) = invite {
                    self.invite_ok(r, i, *role, spaces, arole)?;
                }
                if *role == Role::Admin {
                    let key: AKey = (g.chain + 1, op.device_id.clone(), op.seq, r.hash);
                    if self.m.k_eff(Some(member), Some(&key)) >= 2 {
                        return void("cosign-later");
                    }
                }
                Ok(())
            }
            TeamOp::MemberDeviceAdd {
                member,
                device,
                via_recovery,
                basis,
                ..
            } => {
                let (d, _role) = self.actor(op, None)?;
                let g = if *via_recovery {
                    // relied-on grant: the device that registered the recovery
                    if !self.ctx.has(&basis.op) {
                        return held(basis.op);
                    }
                    match self.m.grants.get(&(basis.op, basis.device.clone())) {
                        Some(g) => g,
                        None => return void("bad-basis"),
                    }
                } else {
                    self.basis(&op.device_id, basis)?
                };
                if d.member != *member {
                    return void("not-own-member");
                }
                if *via_recovery {
                    // A replaced registration is cut (`actor`): its own ops up to the replace stay valid.
                    let live = self.m.recoveries.iter().any(|x| {
                        x.member == *member
                            && x.device == d.device
                            && x.registrar == basis.device
                            && !x.dead
                    });
                    if !d.recovery || !live {
                        return void("not-recovery");
                    }
                } else if d.recovery || d.via_recovery {
                    // a recovery device adds devices only through its own rule
                    return void("recovery-lineage");
                }
                let add = if *via_recovery { 2 } else { 1 };
                self.device_unique(r, &device.device_id(), g.chain + add, member)?;
                Ok(())
            }
            TeamOp::MemberRemove {
                member,
                cuts,
                basis,
            }
            | TeamOp::ShareMemberRemove {
                member,
                cuts,
                basis,
                ..
            } => self.removal(r, member, cuts, basis),
            TeamOp::MemberRoleSet {
                member,
                role,
                devices,
                target_basis,
                target_role_basis,
                basis,
            } => self.role_set(
                r,
                member,
                *role,
                devices,
                target_basis,
                target_role_basis,
                basis,
            ),
            TeamOp::MemberRecoveryRegister {
                member,
                recovery,
                argon2,
                basis,
            } => {
                let (d, _) = self.actor(op, None)?;
                let g = self.basis(&op.device_id, basis)?;
                if d.member != *member || d.recovery || d.via_recovery {
                    return void("role");
                }
                if !argon2_ok(argon2) {
                    return void("argon2-profile");
                }
                for other in self.m.recoveries.iter().filter(|x| {
                    x.member == *member && x.op != r.hash && !x.dead && x.replaced_by.is_none()
                }) {
                    let Some(orec) = self.ctx.rec(&other.op) else {
                        continue;
                    };
                    if other.registrar == op.device_id {
                        // the same device registers once: the earlier one stays
                        if orec.op.seq < op.seq {
                            return void("recovery-exists");
                        }
                        continue;
                    }
                    let Some(od) = self.m.dev(&other.registrar) else {
                        continue;
                    };
                    if od.seniority() <= d.seniority() {
                        return void("recovery-conflict");
                    }
                }
                self.device_unique(r, &recovery.device_id(), g.chain + 1, member)?;
                Ok(())
            }
            TeamOp::MemberRecoveryReplace {
                member,
                recovery,
                argon2,
                basis,
            } => {
                let (d, _) = self.actor(op, None)?;
                if d.member != *member {
                    return void("role");
                }
                if !self.ctx.has(&basis.op) {
                    return held(basis.op);
                }
                let Some(old) =
                    self.m.recoveries.iter().find(|x| {
                        x.op == basis.op && x.device == basis.device && x.member == *member
                    })
                else {
                    return void("bad-basis");
                };
                let _ = old;
                match (recovery, argon2) {
                    (Some(rd), Some(a)) => {
                        if !argon2_ok(a) {
                            return void("argon2-profile");
                        }
                        let chain = self
                            .m
                            .grants
                            .get(&(basis.op, basis.device.clone()))
                            .map_or(1, |g| g.chain);
                        self.device_unique(r, &rd.device_id(), chain, member)?;
                    }
                    (None, None) => {}
                    _ => return void("argon2-profile"),
                }
                // concurrent replaces of one registration: the senior signer wins, equal ranks void both
                for o in &self.ctx.recs {
                    if o.hash == r.hash || !self.valid.contains(&o.hash) {
                        continue;
                    }
                    let Some(TeamOp::MemberRecoveryReplace { basis: ob, .. }) = team_op(o) else {
                        continue;
                    };
                    if ob != basis {
                        continue;
                    }
                    if o.op.device_id == op.device_id {
                        if o.op.seq < op.seq {
                            return void("recovery-conflict");
                        }
                        continue;
                    }
                    let Some(od) = self.m.dev(&o.op.device_id) else {
                        continue;
                    };
                    if od.seniority() <= d.seniority() {
                        return void("recovery-conflict");
                    }
                }
                Ok(())
            }
            TeamOp::RecoveryReject { cut_hash } => {
                let (d, _) = self.actor(op, Some(cut_hash))?;
                let Some(cr) = self.ctx.rec(cut_hash) else {
                    return held(*cut_hash);
                };
                let (member, cuts) = match team_op(cr) {
                    Some(TeamOp::MemberRemove { member, cuts, .. })
                    | Some(TeamOp::ShareMemberRemove { member, cuts, .. }) => (member, cuts),
                    _ => return void("not-a-cut"),
                };
                if !self.m.dev(&cr.op.device_id).is_some_and(|c| c.recovery) {
                    return void("not-recovery-cut");
                }
                let Ok(entries) = cut_entries(self.m, &cr.op.device_id, member, cuts) else {
                    return void("not-a-cut");
                };
                let Some(e) = entries.iter().find(|e| e.device == d.device) else {
                    return void("not-target");
                };
                if op.seq <= e.last_seq {
                    return void("seq");
                }
                Ok(())
            }
            TeamOp::HostPin { .. } => unreachable_content(),
            TeamOp::ExposureAck { removal, basis, .. } => {
                let _ = self.admin(r, basis)?;
                if !self.ctx.has(removal) {
                    return held(*removal);
                }
                if !self.valid.contains(removal) {
                    return void("removal");
                }
                Ok(())
            }
            TeamOp::OwnerTransfer { new_owner, basis } => {
                let (d, role) = self.actor(op, None)?;
                if role != Role::Owner {
                    return void("role");
                }
                let g = self.basis(&op.device_id, basis)?;
                if g.role != Role::Owner {
                    return void("bad-basis");
                }
                self.new_owner_ok(new_owner, &d.member)
            }
            TeamOp::OwnerTransferPropose {
                new_owner,
                owner_seen,
                basis,
            } => {
                let (d, g) = self.admin(r, basis)?;
                if g.role != Role::Admin {
                    return void("role");
                }
                if self.cancelled.contains(&r.hash) {
                    return void("cancelled");
                }
                let Some(owner) = self.m.owner_pre else {
                    return void("no-owner");
                };
                self.new_owner_ok(new_owner, &owner)?;
                if d.member == owner {
                    return void("role");
                }
                if owner_seen.is_empty()
                    || !owner_seen
                        .iter()
                        .all(|s| self.m.dev(&s.device).is_some_and(|x| x.member == owner))
                {
                    return void("owner-seen");
                }
                if self.m.pre_other_admins < 2 {
                    return void("few-admins");
                }
                Ok(())
            }
            TeamOp::OwnerTransferConfirm { propose, basis } => {
                let (_, g) = self.admin(r, basis)?;
                if g.role != Role::Admin {
                    return void("role");
                }
                if !self.ctx.has(propose) {
                    return held(*propose);
                }
                if self.cancelled.contains(propose) {
                    return void("cancelled");
                }
                if !self.proposes.contains(propose) {
                    return void("bad-propose");
                }
                Ok(())
            }
            TeamOp::OwnerTransferCancel { propose } => {
                let _ = self.actor(op, None)?;
                let Some(pr) = self.ctx.rec(propose) else {
                    return held(*propose);
                };
                let Some(TeamOp::OwnerTransferPropose { owner_seen, .. }) = team_op(pr) else {
                    return void("bad-propose");
                };
                match owner_seen.iter().find(|s| s.device == op.device_id) {
                    Some(s) if op.seq > s.seq => Ok(()),
                    _ => void("seq"),
                }
            }
            TeamOp::InviteCreate {
                invite,
                approver,
                role,
                for_member,
                basis,
                ..
            } => {
                let (d, g) = self.admin(r, basis)?;
                if !matches!(role, Role::Admin | Role::Writer | Role::Reader) {
                    return void("role");
                }
                if let Approver::Device(x) = approver {
                    let ok = self.m.active(x)
                        && self
                            .m
                            .dev(x)
                            .and_then(|a| a.role_now())
                            .is_some_and(is_admin_role);
                    if !ok {
                        return void("approver");
                    }
                }
                if let Some(f) = for_member {
                    if d.member != *f {
                        return void("for-member");
                    }
                }
                if let Some(other) = self.m.invites.get(invite) {
                    if other.op != r.hash {
                        if let Some(orec) = self.ctx.rec(&other.op) {
                            if let Some(TeamOp::InviteCreate { basis: ob, .. }) = team_op(orec) {
                                let ok = op_key(self.m, orec, Some(ob));
                                if ok < (g.chain, r.hash) {
                                    return void("duplicate-invite");
                                }
                            }
                        }
                    }
                }
                Ok(())
            }
            TeamOp::InviteRevoke { invite } => {
                let (_, role) = self.actor(op, None)?;
                if !is_admin_role(role) {
                    return void("role");
                }
                let present = self.ctx.recs.iter().any(|x| {
                    matches!(team_op(x), Some(TeamOp::InviteCreate { invite: i, .. }) if i == invite)
                });
                if !present {
                    return held(invite_missing(invite));
                }
                Ok(())
            }
            TeamOp::HubKey { hub, relay, basis } => {
                let (_, g) = self.admin(r, basis)?;
                let rid = relay.device_id();
                let is_member_key = self.ctx.recs.iter().any(|x| match team_op(x) {
                    Some(TeamOp::MemberAdd { device, .. })
                    | Some(TeamOp::MemberDeviceAdd { device, .. }) => device.device_id() == rid,
                    Some(TeamOp::ShareMemberAdd { members, .. }) => {
                        members.iter().any(|m| m.device.device_id() == rid)
                    }
                    Some(TeamOp::MemberRecoveryRegister { recovery, .. }) => {
                        recovery.device_id() == rid
                    }
                    Some(TeamOp::TeamCreate { owner, .. }) => owner.device.device_id() == rid,
                    _ => false,
                });
                if is_member_key {
                    return void("relay");
                }
                match hub.prev {
                    None => {
                        // A share log's root: the Hub the roster named has no `prev`. Later moves name it as their
                        // `prev` and never void it; two roots (siblings) void each other, whatever the order.
                        if !self.share() {
                            return void("hub-prev");
                        }
                        // A later op of the SAME device with the same shape is a replay of this one: void alone
                        // (an earlier one of the same device stands); other devices' roots void each other.
                        let sibling = self.ctx.recs.iter().any(|o| {
                            o.hash != r.hash
                                && matches!(team_op(o), Some(TeamOp::HubKey { hub: oh, .. }) if oh.prev.is_none())
                                && (o.op.device_id != op.device_id || o.op.seq < op.seq)
                        });
                        if sibling {
                            return void("hub-conflict");
                        }
                    }
                    Some(p) => {
                        if !self.ctx.has(&p) {
                            return held(p);
                        }
                        let Some(prev) = self.m.hubs.iter().find(|h| h.op == p) else {
                            return void("hub-prev");
                        };
                        if hub.generation != prev.generation + 1 {
                            return void("hub-generation");
                        }
                        // siblings on one prev: the senior signer wins, equal ranks void both
                        for o in &self.ctx.recs {
                            if o.hash == r.hash || !self.valid.contains(&o.hash) {
                                continue;
                            }
                            let Some(TeamOp::HubKey {
                                hub: oh, basis: ob, ..
                            }) = team_op(o)
                            else {
                                continue;
                            };
                            if oh.prev != Some(p) {
                                continue;
                            }
                            // a replay (same device, later) is void alone and never voids the original
                            if o.op.device_id == op.device_id {
                                if o.op.seq < op.seq {
                                    return void("hub-conflict");
                                }
                                continue;
                            }
                            // the same Hub body re-signed by ANOTHER admin is a replay too: the copy that the
                            // chain moved on from (has a descendant) stands, the other is void alone
                            if *oh == *hub {
                                let has_child = |h: &Hash| {
                                    self.ctx.recs.iter().any(|x| {
                                        matches!(team_op(x), Some(TeamOp::HubKey { hub: xh, .. }) if xh.prev == Some(*h))
                                    })
                                };
                                match (has_child(&o.hash), has_child(&r.hash)) {
                                    (true, false) => return void("hub-conflict"),
                                    (false, true) => continue,
                                    _ => {}
                                }
                            }
                            let oc = grant_of(self.m, ob).map_or(u32::MAX, |x| x.chain);
                            if oc <= g.chain {
                                return void("hub-conflict");
                            }
                        }
                    }
                }
                Ok(())
            }
            TeamOp::ShareCreate {
                share,
                nonce,
                creator,
                relay,
                basis,
                ..
            } => {
                let want = ids::share_id(&self.ctx.team, nonce);
                if self.share() {
                    if op.seq != 1 {
                        return void("not-genesis");
                    }
                    if creator.device.device_id() != op.device_id {
                        return void("creator");
                    }
                    if *share != self.ctx.domain || want != *share {
                        return void("share-id");
                    }
                    if relay.device_id() == op.device_id {
                        return void("relay");
                    }
                    let _ = basis; // informational in a share log (3.3)
                                   // the root is the seq 1 op of the device that signed the roster's applied
                                   // `ShareCreate` (one op: `sync_ops` is unique per device and seq)
                    if self.ctx.creator.as_ref() != Some(&op.device_id) {
                        return void("genesis-not-creator");
                    }
                    return Ok(());
                }
                let (d, _) = self.admin(r, basis)?;
                if want != *share || *share == self.ctx.team {
                    return void("share-id");
                }
                if creator.device.device_id() != op.device_id || creator.member != d.member {
                    return void("creator");
                }
                if let Some(s) = self.m.spaces.get(share) {
                    if s.op != r.hash && s.op < r.hash {
                        return void("duplicate-share");
                    }
                }
                Ok(())
            }
            TeamOp::ShareCredsEnable { .. } => void("creds-later"),
            TeamOp::ShareMemberAdd {
                members,
                rotate,
                history_links,
                grants,
                pending_rewrap,
                basis,
                ..
            } => {
                if self.share()
                    && self
                        .m
                        .dev(&op.device_id)
                        .is_none_or(|d| d.added_op == r.hash)
                {
                    return self.self_add(r, members, rotate.is_some(), basis);
                }
                let (_, g) = self.admin(r, basis)?;
                if rotate.is_some()
                    || !history_links.is_empty()
                    || !grants.is_empty()
                    || !pending_rewrap.is_empty()
                {
                    return void("creds-later");
                }
                let mut seen: HashSet<DeviceId> = HashSet::new();
                for m in members {
                    if !matches!(m.role, Role::Admin | Role::Writer | Role::Reader) {
                        return void("role");
                    }
                    let did = m.device.device_id();
                    if !seen.insert(did.clone()) {
                        return void("duplicate-device");
                    }
                    let derived = ids::member_id(&self.ctx.team, &m.device.ed25519_pub);
                    let first_in_op = members.iter().any(|o| {
                        o.member == m.member
                            && ids::member_id(&self.ctx.team, &o.device.ed25519_pub) == m.member
                    });
                    if derived != m.member
                        && !self.m.members.contains_key(&m.member)
                        && !first_in_op
                    {
                        return void("member-id");
                    }
                    self.device_unique(r, &did, g.chain + 1, &m.member)?;
                }
                Ok(())
            }
            TeamOp::SpacePolicySet { share, basis, .. } => {
                let _ = self.admin(r, basis)?;
                if *share != self.ctx.domain {
                    return void("share-id");
                }
                Ok(())
            }
            TeamOp::TeamPolicySet {
                admin_cosign_k,
                basis,
                ..
            } => {
                let _ = self.admin(r, basis)?;
                if admin_cosign_k.is_some() && self.actor(op, None)?.1 != Role::Owner {
                    return void("role");
                }
                Ok(())
            }
        }
    }

    /// The question `roster::may_cut` asks about a cut that is not an op yet.
    pub fn cut_question(
        &self,
        signer: &DeviceId,
        signer_basis: &GrantRef,
        cut: &Cut,
        seq: u64,
    ) -> Res<()> {
        let Some(d) = self.m.dev(signer) else {
            return void("not-member");
        };
        let Some(role) = d.role_at(seq) else {
            return void("not-member");
        };
        let sg = self.basis(signer, signer_basis)?;
        let Some(t) = self.m.dev(&cut.device) else {
            return void("cut-device");
        };
        let entries = match cut_entries(self.m, signer, &t.member, std::slice::from_ref(cut)) {
            Ok(e) => e,
            Err(c) => return void(c),
        };
        let who = Who {
            device: signer,
            seq,
            hash: [0u8; 32],
        };
        let e = entries
            .iter()
            .find(|e| e.device == cut.device)
            .ok_or(AuthState::Void("cut-device"))?;
        self.may_cut(&who, d, role, sg, e, &entries)
    }

    fn new_owner_ok(&self, new_owner: &MemberId, current: &MemberId) -> Res<()> {
        if new_owner == current {
            return void("new-owner");
        }
        let any = self
            .m
            .active_devices_of(new_owner)
            .iter()
            .any(|d| !d.recovery && !d.via_recovery);
        if !any {
            return void("new-owner");
        }
        Ok(())
    }

    // ---- removals and cuts -------------------------------------------------------------------------

    fn removal(&self, r: &Rec, member: &MemberId, cuts: &[Cut], basis: &GrantRef) -> Res<()> {
        // a cut contained in this very op never voids the op (a member leaving cuts his own devices)
        let (d, role) = self.actor(&r.op, Some(&r.hash))?;
        let sg = self.basis(&r.op.device_id, basis)?;
        let entries = match cut_entries(self.m, &r.op.device_id, member, cuts) {
            Ok(e) => e,
            Err(c) => return void(c),
        };
        let own = d.member == *member;
        if !self.share() && self.m.owner_member == Some(*member) {
            // design 4.3 rule (d): any active admin or the owner cuts a recovery device or a device it added,
            // also of the owner member (the containment of a stolen phrase); the owner's original devices stay
            // protected
            let only_recovery_lineage = !entries.is_empty()
                && entries.iter().all(|e| {
                    self.m
                        .dev(&e.device)
                        .is_some_and(|t| t.recovery || t.via_recovery)
                });
            if !own && !only_recovery_lineage {
                return void("cut-owner");
            }
            if !own {
                // handled by `may_cut` (rule d)
            } else {
                let all = self
                    .m
                    .active_devices_of(member)
                    .iter()
                    .all(|x| entries.iter().any(|e| e.device == x.device));
                if all {
                    return void("owner-leave");
                }
            }
        }
        let mut missing: Option<Hash> = None;
        for e in &entries {
            let who = Who {
                device: &r.op.device_id,
                seq: r.op.seq,
                hash: r.hash,
            };
            match self.may_cut(&who, d, role, sg, e, &entries) {
                Ok(()) => {}
                Err(AuthState::Held { missing: h }) => missing = missing.or(Some(h)),
                Err(v) => return Err(v),
            }
        }
        if let Some(h) = missing {
            return held(h);
        }
        if d.recovery {
            for e in entries.iter().filter(|e| e.listed && e.last_seq > 0) {
                match self.ctx.at(&e.device, e.last_seq) {
                    None => return held(e.last_hash),
                    Some(x) if x.hash != e.last_hash => return void("cut-head"),
                    _ => {}
                }
            }
            if self.rejected.contains(&r.hash) {
                return void("rejected");
            }
        }
        Ok(())
    }

    fn may_cut(
        &self,
        r: &Who<'_>,
        d: &DevInfo,
        role: Role,
        sg: &GInfo,
        e: &CutEntry,
        my_entries: &[CutEntry],
    ) -> Res<()> {
        let Some(tgt) = self.m.dev(&e.device) else {
            return void("cut-device");
        };
        if !self.ctx.has(&e.target_role_basis.op) {
            return held(e.target_role_basis.op);
        }
        if e.target_role_basis.device != e.device {
            return void("cut-basis");
        }
        let Some(tg) = grant_of(self.m, &e.target_role_basis) else {
            return void("cut-basis");
        };
        if d.member == tgt.member {
            if tgt.device == d.device || tgt.recovery || tgt.via_recovery || d.recovery {
                return Ok(());
            }
            return if d.seniority() < tgt.seniority() {
                Ok(())
            } else {
                void("junior-cut-senior")
            };
        }
        let admin_signer = is_admin_role(role) && is_admin_role(sg.role);
        // design 4.3 rule (d): a recovery device or a device added by one is cut by any active admin or the owner
        // alone, whatever role it holds or would hold
        if admin_signer && (tgt.recovery || tgt.via_recovery) {
            return Ok(());
        }
        match tg.role {
            Role::Owner => void("cut-owner"),
            Role::Relay => void("cut-relay"),
            Role::Writer | Role::Reader => {
                if admin_signer {
                    Ok(())
                } else {
                    void("role")
                }
            }
            Role::Admin => {
                if !admin_signer {
                    return void("role");
                }
                if role == Role::Owner || sg.role == Role::Owner {
                    return Ok(());
                }
                let Some(tb) = e.target_basis.as_ref() else {
                    return void("cut-basis");
                };
                let Some(tgr) = grant_of(self.m, tb) else {
                    return void("cut-basis");
                };
                if sg.chain < tgr.chain {
                    return Ok(());
                }
                if sg.chain > tgr.chain {
                    return void("junior-cut-senior");
                }
                if self.share() {
                    return void("equal-rank");
                }
                if self.m.k_eff(Some(&tgt.member), None) >= 2 {
                    return void("cosign-later");
                }
                if self.mutual_conflict(r, &tgt.member, my_entries) {
                    return void("cut-conflict");
                }
                Ok(())
            }
        }
    }

    /// Two equal-rank admins cutting each other at the same time: each cut is above what the other saw, so
    /// neither is decided by a hash or a clock; both are void and the team re-decides.
    fn mutual_conflict(&self, r: &Who<'_>, tgt_member: &MemberId, mine: &[CutEntry]) -> bool {
        let my_member = self.m.dev(r.device).map(|d| d.member);
        for o in &self.ctx.recs {
            if o.hash == r.hash {
                continue;
            }
            let (om, oc) = match team_op(o) {
                Some(TeamOp::MemberRemove { member, cuts, .. })
                | Some(TeamOp::ShareMemberRemove { member, cuts, .. }) => (member, cuts),
                _ => continue,
            };
            let Some(od) = self.m.dev(&o.op.device_id) else {
                continue;
            };
            if od.member != *tgt_member || Some(*om) != my_member {
                continue;
            }
            let Ok(oe) = cut_entries(self.m, &o.op.device_id, om, oc) else {
                continue;
            };
            let Some(o_on_me) = oe.iter().find(|e| e.device == *r.device) else {
                continue;
            };
            let Some(me_on_o) = mine.iter().find(|e| e.device == o.op.device_id) else {
                continue;
            };
            if o.op.seq > me_on_o.last_seq && r.seq > o_on_me.last_seq {
                return true;
            }
        }
        false
    }

    fn in_role_chain(&self, from: &GrantRef, target: &Hash) -> bool {
        let mut cur = from.op;
        for _ in 0..64 {
            if cur == *target {
                return true;
            }
            match self.ctx.rec(&cur).and_then(team_op) {
                Some(TeamOp::MemberRoleSet {
                    target_role_basis, ..
                }) => cur = target_role_basis.op,
                _ => return false,
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn role_set(
        &self,
        r: &Rec,
        member: &MemberId,
        role: Role,
        devices: &[RoleBoundary],
        target_basis: &Option<GrantRef>,
        target_role_basis: &GrantRef,
        basis: &GrantRef,
    ) -> Res<()> {
        let (d, g) = self.admin(r, basis)?;
        let arole = self.actor(&r.op, None)?.1;
        if !matches!(role, Role::Admin | Role::Writer | Role::Reader) {
            return void("role");
        }
        if !self.m.members.contains_key(member) {
            return void("no-such-member");
        }
        let mut seen: HashSet<&DeviceId> = HashSet::new();
        for b in devices {
            match self.m.dev(&b.device) {
                Some(t) if t.member == *member && !t.relay && seen.insert(&b.device) => {}
                _ => return void("cut-device"),
            }
        }
        if !self.ctx.has(&target_role_basis.op) {
            return held(target_role_basis.op);
        }
        let Some(trg) = grant_of(self.m, target_role_basis) else {
            return void("cut-basis");
        };
        if !devices.iter().any(|b| b.device == target_role_basis.device) {
            return void("cut-basis");
        }
        // a valid cut dominates every grant of its target that the signer of the cut did not see
        for b in devices {
            for c in self.m.cuts_of(&b.device) {
                if let Some(rb) = &c.role_basis {
                    if !self.in_role_chain(rb, &r.hash) {
                        return void("cut-dominates");
                    }
                }
            }
        }
        if trg.role == Role::Owner {
            return void("owner-role");
        }
        if role == Role::Admin && trg.role != Role::Admin {
            if !self.share() {
                let key: AKey = (g.chain + 1, r.op.device_id.clone(), r.op.seq, r.hash);
                if self.m.k_eff(Some(member), Some(&key)) >= 2 {
                    return void("cosign-later");
                }
            }
            return Ok(());
        }
        if trg.role == Role::Admin && role != Role::Admin && d.member != *member {
            // demotion of an admin: the rules of a cut
            if arole == Role::Owner || g.role == Role::Owner {
                return Ok(());
            }
            let Some(tb) = target_basis.as_ref() else {
                return void("cut-basis");
            };
            let Some(tgr) = grant_of(self.m, tb) else {
                return void("cut-basis");
            };
            if g.chain < tgr.chain {
                return Ok(());
            }
            if g.chain > tgr.chain {
                return void("junior-cut-senior");
            }
            if self.share() {
                return void("equal-rank");
            }
            if self.m.k_eff(Some(member), None) >= 2 {
                return void("cosign-later");
            }
        }
        Ok(())
    }

    // ---- content ------------------------------------------------------------------------------------

    fn content(&self, r: &Rec) -> Res<()> {
        let (_, role) = self.actor(&r.op, None)?;
        if matches!(role, Role::Reader | Role::Relay) {
            return void("role");
        }
        if self.share() {
            static_rules::check_share_content(&r.op.body).or_else(void)?;
            if let Some(uid) = upsert_uid(&r.op.body) {
                if !ids::uid_derives_from(&uid, &r.op.device_id, r.op.seq)
                    && !self.created.contains(&uid)
                {
                    return void("uid");
                }
            }
        }
        Ok(())
    }
}

/// Who signs the removal being judged (an op, or the question of `may_cut`).
pub(crate) struct Who<'a> {
    pub device: &'a DeviceId,
    pub seq: u64,
    pub hash: Hash,
}

fn unreachable_content() -> Res<()> {
    void("domain")
}

pub(crate) fn upsert_uid(body: &OpBody) -> Option<Uid> {
    match body {
        OpBody::HostUpsert { host_uid, .. } => Some(*host_uid),
        OpBody::GroupUpsert { group_uid, .. } => Some(*group_uid),
        OpBody::IdentityUpsert { identity_uid, .. } => Some(*identity_uid),
        _ => None,
    }
}

pub(crate) fn argon2_ok(p: &Argon2Profile) -> bool {
    let c = sshub_sync_proto::limits::ARGON2_MASTER_PROFILE;
    p.m_kib == c.mem_kib && p.t == c.iters && p.p == 1
}
