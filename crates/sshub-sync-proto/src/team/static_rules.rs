//! Static rules: refusals that depend on the op alone, never on the log (design 4.2). The
//! authority state stores a violating op void; the ingest of a team domain calls these first.

use super::ids;
use super::ops::*;
use crate::crypto::DevicePublic;
use crate::oplog::{HostFields, IdentityFields, OpBody};
use crate::uid::{DEFAULT_IDENTITY_UID, FAVORITES_GROUP_UID};

/// A space or shared host name: not empty, neither `@` nor `/` (the qualified form `space/host`
/// and `host@x` must parse unambiguously).
fn name_ok(name: &str) -> bool {
    !name.is_empty() && !name.contains(['@', '/'])
}

/// Shape limits and stage rules of one team op. `Err` carries the stable reason code.
pub fn check_op(op: &TeamOp) -> Result<(), &'static str> {
    match op {
        TeamOp::TeamCreate {
            team,
            nonce,
            name,
            owner,
            ..
        } => {
            if !name_ok(name) {
                return Err("name");
            }
            if *team != ids::team_id(&owner.device.ed25519_pub, nonce) {
                return Err("team-id");
            }
        }
        TeamOp::ShareCreate { name, creds, .. } => {
            if !name_ok(name) {
                return Err("name");
            }
            if *creds != CredsMode::None {
                return Err("creds-later");
            }
        }
        TeamOp::ShareCredsEnable { .. } => return Err("creds-later"),
        TeamOp::MemberRoleSet { devices, .. } if !(1..=8).contains(&devices.len()) => {
            return Err("devices")
        }
        TeamOp::ShareMemberAdd {
            members, rotate, ..
        } => {
            if !(1..=16).contains(&members.len()) {
                return Err("members");
            }
            if rotate.as_ref().is_some_and(|r| !rotate_ok(r)) {
                return Err("rotate");
            }
        }
        _ => {}
    }
    Ok(())
}

fn rotate_ok(r: &ShareKeyRotateBody) -> bool {
    r.seen.len() <= 256 && r.recipients.len() <= 200
}

/// Share-domain content rules (design 4.2): refused outright are the local-only columns
/// `secret_lookup`, `has_password`, `favorite`, names containing `@` or `/`, the seeded Default
/// identity and the Favorites group (B6). Group and identity names are free text.
pub fn check_share_content(body: &OpBody) -> Result<(), &'static str> {
    match body {
        OpBody::HostUpsert { fields, .. } => host_fields_ok(fields),
        OpBody::IdentityUpsert {
            identity_uid,
            fields,
        } => identity_fields_ok(identity_uid, fields),
        _ => Ok(()),
    }
}

fn host_fields_ok(f: &HostFields) -> Result<(), &'static str> {
    if f.secret_lookup.is_some() || f.has_password.is_some() || f.favorite.is_some() {
        return Err("local-only-field");
    }
    if f.name.as_deref().is_some_and(|n| !name_ok(n)) {
        return Err("name");
    }
    if f.group_uids
        .as_ref()
        .is_some_and(|g| g.contains(&FAVORITES_GROUP_UID))
    {
        return Err("favorites");
    }
    Ok(())
}

fn identity_fields_ok(uid: &crate::uid::Uid, f: &IdentityFields) -> Result<(), &'static str> {
    if *uid == DEFAULT_IDENTITY_UID {
        return Err("seeded-identity");
    }
    if f.has_password.is_some() {
        return Err("local-only-field");
    }
    Ok(())
}

/// Everything in a team op that the terminal must check against a shape rule of its own (device ids,
/// public keys, free text). One exhaustive walk with no wildcard arm, so a new variant must say what it
/// carries before it compiles.
#[derive(Default, Debug)]
pub struct Parts<'a> {
    /// Every device id the op names (must be 16 lowercase hex characters).
    pub devices: Vec<&'a str>,
    /// Every device key the op carries (must be a valid key set).
    pub keys: Vec<&'a DevicePublic>,
    /// Names of people, devices and spaces (single line, trimmed, no bidi controls).
    pub names: Vec<&'a str>,
    /// Other free text: `(what, text)`, single line.
    pub lines: Vec<(&'static str, &'a str)>,
}

impl<'a> Parts<'a> {
    fn grant(&mut self, g: &'a GrantRef) {
        self.devices.push(&g.device);
    }

    fn cuts(&mut self, cuts: &'a [Cut]) {
        for c in cuts {
            self.devices.push(&c.device);
            if let Some(b) = &c.target_basis {
                self.grant(b);
            }
            self.grant(&c.target_role_basis);
        }
    }

    fn dev(&mut self, d: &'a Dev) {
        self.keys.push(&d.device);
        self.names.push(&d.name);
    }

    fn hub(&mut self, h: &'a HubRef) {
        self.lines.push(("hub address", &h.address));
    }

    fn rotate(&mut self, r: &'a ShareKeyRotateBody) {
        self.grant(&r.basis);
        self.devices
            .extend(r.seen.iter().map(|s| s.device.as_str()));
        self.cuts(&r.cuts);
        self.devices.extend(r.recipients.iter().map(String::as_str));
        self.devices
            .extend(r.grants.iter().map(|g| g.device.as_str()));
    }
}

pub fn parts(op: &TeamOp) -> Parts<'_> {
    let mut p = Parts::default();
    match op {
        TeamOp::TeamCreate {
            name,
            owner,
            relay,
            hub,
            ..
        } => {
            p.names.push(name);
            p.dev(owner);
            p.keys.push(relay);
            p.hub(hub);
        }
        TeamOp::MemberAdd {
            device,
            name,
            basis,
            ..
        } => {
            p.keys.push(device);
            p.names.push(name);
            p.grant(basis);
        }
        TeamOp::MemberRemove { cuts, basis, .. } => {
            p.cuts(cuts);
            p.grant(basis);
        }
        TeamOp::MemberRoleSet {
            devices,
            target_basis,
            target_role_basis,
            basis,
            ..
        } => {
            p.devices.extend(devices.iter().map(|d| d.device.as_str()));
            if let Some(b) = target_basis {
                p.grant(b);
            }
            p.grant(target_role_basis);
            p.grant(basis);
        }
        TeamOp::MemberDeviceAdd {
            device,
            name,
            basis,
            ..
        } => {
            p.keys.push(device);
            p.names.push(name);
            p.grant(basis);
        }
        TeamOp::MemberRecoveryRegister {
            recovery, basis, ..
        } => {
            p.keys.push(recovery);
            p.grant(basis);
        }
        TeamOp::MemberRecoveryReplace {
            recovery, basis, ..
        } => {
            p.keys.extend(recovery);
            p.grant(basis);
        }
        TeamOp::RecoveryReject { .. }
        | TeamOp::HostPin { .. }
        | TeamOp::OwnerTransferCancel { .. } => {}
        TeamOp::ExposureAck { reason, basis, .. } => {
            p.lines.push(("reason", reason));
            p.grant(basis);
        }
        TeamOp::OwnerTransfer { basis, .. } | TeamOp::OwnerTransferConfirm { basis, .. } => {
            p.grant(basis)
        }
        TeamOp::OwnerTransferPropose {
            owner_seen, basis, ..
        } => {
            p.devices
                .extend(owner_seen.iter().map(|s| s.device.as_str()));
            p.grant(basis);
        }
        TeamOp::InviteCreate {
            approver,
            label,
            basis,
            ..
        } => {
            if let Approver::Device(d) = approver {
                p.devices.push(d);
            }
            p.lines.push(("label", label));
            p.grant(basis);
        }
        TeamOp::InviteRevoke { .. } => {}
        TeamOp::HubKey { hub, relay, basis } => {
            p.hub(hub);
            p.keys.push(relay);
            p.grant(basis);
        }
        TeamOp::ShareCreate {
            name,
            relay,
            creator,
            basis,
            ..
        } => {
            p.names.push(name);
            p.keys.push(relay);
            p.dev(creator);
            p.grant(basis);
        }
        TeamOp::ShareCredsEnable { rotate, basis, .. } => {
            p.rotate(rotate);
            p.grant(basis);
        }
        TeamOp::ShareMemberAdd {
            members,
            rotate,
            grants,
            basis,
            ..
        } => {
            for m in members {
                p.keys.push(&m.device);
                p.names.push(&m.name);
            }
            if let Some(r) = rotate {
                p.rotate(r);
            }
            p.devices.extend(grants.iter().map(|g| g.device.as_str()));
            p.grant(basis);
        }
        TeamOp::ShareMemberRemove { cuts, basis, .. } => {
            p.cuts(cuts);
            p.grant(basis);
        }
        TeamOp::SpacePolicySet { allow, basis, .. } => {
            p.lines
                .extend(allow.iter().map(|a| ("allowed feature", a.as_str())));
            p.grant(basis);
        }
        TeamOp::TeamPolicySet { basis, .. } => p.grant(basis),
    }
    p
}
