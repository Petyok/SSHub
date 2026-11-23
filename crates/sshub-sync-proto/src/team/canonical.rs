//! Canonical bytes of [`TeamOp`] (plan section 3 header, same rule as `oplog::canonical`): compact
//! JSON from a hand-ordered encoder, fields in the order of the type definition, hex lowercase,
//! `Vec<u8>` as padded base64, integers as plain literals, `Option` always present as `null`,
//! enums as the lowercase strings of [`super::ops`]. The op body is
//! `{"Team":{"<Variant>":{...}}}`; [`encode`] writes the `{"<Variant>":{...}}` part and
//! [`decode`] reads it. The decoder is lenient about nothing: `decode_op` re-encodes and refuses
//! any bytes the encoder would not have written.

use anyhow::{anyhow, bail, ensure, Result};
use serde_json::{Map, Value};
use std::io::Write;

use super::ops::*;
use crate::crypto::DevicePublic;
use crate::oplog::canonical::{
    as_obj, b64, get, get_32, get_array, get_bool, get_bytes, get_i64, get_string, get_u64,
    get_uid, hex32, hex_lower, str_of, string, uid_str, Obj,
};

// ---------------------------------------------------------------- encoding

fn num(b: &mut Vec<u8>, n: impl std::fmt::Display) {
    write!(b, "{n}").expect("vec write");
}

fn boolean(b: &mut Vec<u8>, v: bool) {
    b.extend_from_slice(if v { b"true" } else { b"false" });
}

fn null(b: &mut Vec<u8>) {
    b.extend_from_slice(b"null");
}

fn opt<T>(b: &mut Vec<u8>, v: &Option<T>, f: impl FnOnce(&mut Vec<u8>, &T)) {
    match v {
        Some(v) => f(b, v),
        None => null(b),
    }
}

fn arr<T>(b: &mut Vec<u8>, items: &[T], f: impl Fn(&mut Vec<u8>, &T)) {
    b.push(b'[');
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            b.push(b',');
        }
        f(b, x);
    }
    b.push(b']');
}

fn id(b: &mut Vec<u8>, d: &DomainId) {
    string(b, &d.hex());
}

fn hex16(b: &mut Vec<u8>, bytes: &[u8; 16]) {
    string(b, &hex_lower(bytes));
}

fn dev_pub(b: &mut Vec<u8>, d: &DevicePublic) {
    let mut o = Obj::new(b);
    hex32(o.key("ed25519_pub"), &d.ed25519_pub);
    hex32(o.key("x25519_pub"), &d.x25519_pub);
    b64(o.key("mlkem_pub"), &d.mlkem_pub);
    o.end();
}

fn grant_ref(b: &mut Vec<u8>, g: &GrantRef) {
    let mut o = Obj::new(b);
    hex32(o.key("op"), &g.op);
    string(o.key("device"), &g.device);
    o.end();
}

fn cut(b: &mut Vec<u8>, c: &Cut) {
    let mut o = Obj::new(b);
    string(o.key("device"), &c.device);
    num(o.key("last_seq"), c.last_seq);
    hex32(o.key("last_hash"), &c.last_hash);
    opt(o.key("target_basis"), &c.target_basis, grant_ref);
    grant_ref(o.key("target_role_basis"), &c.target_role_basis);
    num(o.key("last_seen_counter"), c.last_seen_counter);
    boolean(o.key("void_recovery"), c.void_recovery);
    o.end();
}

fn dev(b: &mut Vec<u8>, d: &Dev) {
    let mut o = Obj::new(b);
    id(o.key("member"), &d.member);
    dev_pub(o.key("device"), &d.device);
    string(o.key("name"), &d.name);
    o.end();
}

fn hub_ref(b: &mut Vec<u8>, h: &HubRef) {
    let mut o = Obj::new(b);
    string(o.key("address"), &h.address);
    hex32(o.key("ssh_fp"), &h.ssh_fp);
    num(o.key("generation"), h.generation);
    opt(o.key("prev"), &h.prev, hex32);
    o.end();
}

fn approver(b: &mut Vec<u8>, a: &Approver) {
    match a {
        Approver::Any => string(b, "any"),
        Approver::Device(d) => {
            let mut o = Obj::new(b);
            string(o.key("device"), d);
            o.end();
        }
    }
}

fn argon2(b: &mut Vec<u8>, a: &Argon2Profile) {
    let mut o = Obj::new(b);
    num(o.key("m_kib"), a.m_kib);
    num(o.key("t"), a.t);
    num(o.key("p"), a.p);
    o.end();
}

fn ids(b: &mut Vec<u8>, items: &[DomainId]) {
    arr(b, items, id);
}

fn hashes(b: &mut Vec<u8>, items: &[[u8; 32]]) {
    arr(b, items, hex32);
}

fn devices(b: &mut Vec<u8>, items: &[String]) {
    arr(b, items, |b, d| string(b, d));
}

fn cuts(b: &mut Vec<u8>, items: &[Cut]) {
    arr(b, items, cut);
}

fn grants(b: &mut Vec<u8>, items: &[Grant]) {
    arr(b, items, |b, g| {
        let mut o = Obj::new(b);
        string(o.key("device"), &g.device);
        b64(o.key("wrapped"), &g.wrapped);
        o.end();
    });
}

fn history_links(b: &mut Vec<u8>, items: &[HistoryLink]) {
    arr(b, items, |b, l| {
        let mut o = Obj::new(b);
        num(o.key("epoch"), l.epoch);
        b64(o.key("wrapped"), &l.wrapped);
        o.end();
    });
}

fn rotate(b: &mut Vec<u8>, r: &ShareKeyRotateBody) {
    let mut o = Obj::new(b);
    id(o.key("share"), &r.share);
    num(o.key("key_epoch"), r.key_epoch);
    hex32(o.key("key_id"), &r.key_id);
    opt(o.key("prev_key_id"), &r.prev_key_id, hex32);
    grant_ref(o.key("basis"), &r.basis);
    arr(o.key("seen"), &r.seen, |b, s| {
        let mut so = Obj::new(b);
        string(so.key("device"), &s.device);
        num(so.key("seq"), s.seq);
        hex32(so.key("op"), &s.op);
        so.end();
    });
    string(o.key("cause"), r.cause.as_str());
    cuts(o.key("cuts"), &r.cuts);
    devices(o.key("recipients"), &r.recipients);
    grants(o.key("grants"), &r.grants);
    history_links(o.key("history_links"), &r.history_links);
    o.end();
}

fn share_member(b: &mut Vec<u8>, m: &ShareMember) {
    let mut o = Obj::new(b);
    id(o.key("member"), &m.member);
    dev_pub(o.key("device"), &m.device);
    string(o.key("name"), &m.name);
    string(o.key("role"), m.role.as_str());
    opt(o.key("invite"), &m.invite, id);
    o.end();
}

/// Writes `{"<Variant>":{fields in contract order}}`.
pub fn encode(op: &TeamOp, b: &mut Vec<u8>) {
    let mut outer = Obj::new(b);
    let b = outer.key(op.kind());
    let mut o = Obj::new(b);
    match op {
        TeamOp::TeamCreate {
            team,
            nonce,
            name,
            preset,
            k,
            min_format,
            owner,
            relay,
            hub,
        } => {
            id(o.key("team"), team);
            hex16(o.key("nonce"), nonce);
            string(o.key("name"), name);
            string(o.key("preset"), preset.as_str());
            num(o.key("k"), k);
            num(o.key("min_format"), min_format);
            dev(o.key("owner"), owner);
            dev_pub(o.key("relay"), relay);
            hub_ref(o.key("hub"), hub);
        }
        TeamOp::MemberAdd {
            member,
            device,
            name,
            role,
            invite,
            spaces,
            basis,
        } => {
            id(o.key("member"), member);
            dev_pub(o.key("device"), device);
            string(o.key("name"), name);
            string(o.key("role"), role.as_str());
            opt(o.key("invite"), invite, id);
            ids(o.key("spaces"), spaces);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::MemberRemove {
            member,
            cuts: c,
            basis,
        } => {
            id(o.key("member"), member);
            cuts(o.key("cuts"), c);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::MemberRoleSet {
            member,
            role,
            devices: d,
            target_basis,
            target_role_basis,
            basis,
        } => {
            id(o.key("member"), member);
            string(o.key("role"), role.as_str());
            arr(o.key("devices"), d, |b, x| {
                let mut so = Obj::new(b);
                string(so.key("device"), &x.device);
                num(so.key("effective_after_seq"), x.effective_after_seq);
                so.end();
            });
            opt(o.key("target_basis"), target_basis, grant_ref);
            grant_ref(o.key("target_role_basis"), target_role_basis);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::MemberDeviceAdd {
            member,
            device,
            name,
            via_recovery,
            basis,
        } => {
            id(o.key("member"), member);
            dev_pub(o.key("device"), device);
            string(o.key("name"), name);
            boolean(o.key("via_recovery"), *via_recovery);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::MemberRecoveryRegister {
            member,
            recovery,
            argon2: a,
            basis,
        } => {
            id(o.key("member"), member);
            dev_pub(o.key("recovery"), recovery);
            argon2(o.key("argon2"), a);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::MemberRecoveryReplace {
            member,
            recovery,
            argon2: a,
            basis,
        } => {
            id(o.key("member"), member);
            opt(o.key("recovery"), recovery, dev_pub);
            opt(o.key("argon2"), a, argon2);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::RecoveryReject { cut_hash } => hex32(o.key("cut_hash"), cut_hash),
        TeamOp::HostPin { host_uid, fp } => {
            uid_str(o.key("host_uid"), host_uid);
            hex32(o.key("fp"), fp);
        }
        TeamOp::ExposureAck {
            removal,
            cred_ids,
            reason,
            basis,
        } => {
            hex32(o.key("removal"), removal);
            hashes(o.key("cred_ids"), cred_ids);
            string(o.key("reason"), reason);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::OwnerTransfer { new_owner, basis } => {
            id(o.key("new_owner"), new_owner);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::OwnerTransferPropose {
            new_owner,
            owner_seen,
            basis,
        } => {
            id(o.key("new_owner"), new_owner);
            arr(o.key("owner_seen"), owner_seen, |b, s| {
                let mut so = Obj::new(b);
                string(so.key("device"), &s.device);
                num(so.key("seq"), s.seq);
                so.end();
            });
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::OwnerTransferConfirm { propose, basis } => {
            hex32(o.key("propose"), propose);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::OwnerTransferCancel { propose } => hex32(o.key("propose"), propose),
        TeamOp::InviteCreate {
            invite,
            approver: a,
            role,
            spaces,
            for_member,
            expiry,
            ssh_pub,
            label,
            basis,
        } => {
            id(o.key("invite"), invite);
            approver(o.key("approver"), a);
            string(o.key("role"), role.as_str());
            ids(o.key("spaces"), spaces);
            opt(o.key("for_member"), for_member, id);
            num(o.key("expiry"), expiry);
            hex32(o.key("ssh_pub"), ssh_pub);
            string(o.key("label"), label);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::InviteRevoke { invite } => id(o.key("invite"), invite),
        TeamOp::HubKey { hub, relay, basis } => {
            hub_ref(o.key("hub"), hub);
            dev_pub(o.key("relay"), relay);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::ShareCreate {
            share,
            nonce,
            name,
            creds,
            relay,
            creator,
            basis,
        } => {
            id(o.key("share"), share);
            hex16(o.key("nonce"), nonce);
            string(o.key("name"), name);
            string(o.key("creds"), creds.as_str());
            dev_pub(o.key("relay"), relay);
            dev(o.key("creator"), creator);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::ShareCredsEnable {
            share,
            rotate: r,
            basis,
        } => {
            id(o.key("share"), share);
            rotate(o.key("rotate"), r);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::ShareMemberAdd {
            share,
            members,
            history,
            baseline,
            rotate: r,
            pending_rewrap,
            history_links: links,
            grants: g,
            basis,
        } => {
            id(o.key("share"), share);
            arr(o.key("members"), members, share_member);
            string(o.key("history"), history.as_str());
            hex32(o.key("baseline"), baseline);
            opt(o.key("rotate"), r, rotate);
            hashes(o.key("pending_rewrap"), pending_rewrap);
            history_links(o.key("history_links"), links);
            grants(o.key("grants"), g);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::ShareMemberRemove {
            share,
            member,
            cuts: c,
            basis,
        } => {
            id(o.key("share"), share);
            id(o.key("member"), member);
            cuts(o.key("cuts"), c);
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::SpacePolicySet {
            share,
            allow,
            basis,
        } => {
            id(o.key("share"), share);
            arr(o.key("allow"), allow, |b, s| string(b, s));
            grant_ref(o.key("basis"), basis);
        }
        TeamOp::TeamPolicySet {
            min_format,
            admin_cosign_k,
            basis,
        } => {
            opt(o.key("min_format"), min_format, |b, v| num(b, v));
            opt(o.key("admin_cosign_k"), admin_cosign_k, |b, v| num(b, v));
            grant_ref(o.key("basis"), basis);
        }
    }
    o.end();
    outer.end();
}

// ---------------------------------------------------------------- decoding

fn id_of(v: &Value, k: &str) -> Result<DomainId> {
    DomainId::parse(&str_of(v, k)?).map_err(|e| anyhow!("{k}: {e}"))
}

fn get_id(m: &Map<String, Value>, k: &str) -> Result<DomainId> {
    id_of(get(m, k)?, k)
}

fn hex_of<const N: usize>(v: &Value, k: &str) -> Result<[u8; N]> {
    let h = str_of(v, k)?;
    ensure!(
        h.len() == 2 * N
            && h.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "{k} must be {} lowercase hex characters",
        2 * N
    );
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

fn get_16(m: &Map<String, Value>, k: &str) -> Result<[u8; 16]> {
    hex_of(get(m, k)?, k)
}

fn get_u8(m: &Map<String, Value>, k: &str) -> Result<u8> {
    u8::try_from(get_u64(m, k)?).map_err(|_| anyhow!("{k} does not fit a byte"))
}

fn get_u16(m: &Map<String, Value>, k: &str) -> Result<u16> {
    u16::try_from(get_u64(m, k)?).map_err(|_| anyhow!("{k} does not fit 16 bits"))
}

fn get_u32(m: &Map<String, Value>, k: &str) -> Result<u32> {
    u32::try_from(get_u64(m, k)?).map_err(|_| anyhow!("{k} does not fit 32 bits"))
}

/// `null` is `None`, anything else goes through `f`.
fn get_opt<T>(
    m: &Map<String, Value>,
    k: &str,
    f: impl FnOnce(&Value) -> Result<T>,
) -> Result<Option<T>> {
    match get(m, k)? {
        Value::Null => Ok(None),
        v => Ok(Some(f(v)?)),
    }
}

fn get_list<T>(
    m: &Map<String, Value>,
    k: &str,
    f: impl Fn(&Map<String, Value>) -> Result<T>,
) -> Result<Vec<T>> {
    get_array(m, k)?.iter().map(|v| f(as_obj(v)?)).collect()
}

fn get_scalars<T>(
    m: &Map<String, Value>,
    k: &str,
    f: impl Fn(&Value, &str) -> Result<T>,
) -> Result<Vec<T>> {
    get_array(m, k)?.iter().map(|v| f(v, k)).collect()
}

fn dev_pub_of(m: &Map<String, Value>) -> Result<DevicePublic> {
    Ok(DevicePublic {
        ed25519_pub: get_32(m, "ed25519_pub")?,
        x25519_pub: get_32(m, "x25519_pub")?,
        mlkem_pub: get_bytes(m, "mlkem_pub")?,
    })
}

fn get_dev_pub(m: &Map<String, Value>, k: &str) -> Result<DevicePublic> {
    dev_pub_of(as_obj(get(m, k)?)?)
}

fn grant_ref_of(m: &Map<String, Value>) -> Result<GrantRef> {
    Ok(GrantRef {
        op: get_32(m, "op")?,
        device: get_string(m, "device")?,
    })
}

fn get_grant_ref(m: &Map<String, Value>, k: &str) -> Result<GrantRef> {
    grant_ref_of(as_obj(get(m, k)?)?)
}

fn cut_of(m: &Map<String, Value>) -> Result<Cut> {
    Ok(Cut {
        device: get_string(m, "device")?,
        last_seq: get_u64(m, "last_seq")?,
        last_hash: get_32(m, "last_hash")?,
        target_basis: get_opt(m, "target_basis", |v| grant_ref_of(as_obj(v)?))?,
        target_role_basis: get_grant_ref(m, "target_role_basis")?,
        last_seen_counter: get_u64(m, "last_seen_counter")?,
        void_recovery: get_bool(m, "void_recovery")?,
    })
}

fn dev_of(m: &Map<String, Value>) -> Result<Dev> {
    Ok(Dev {
        member: get_id(m, "member")?,
        device: get_dev_pub(m, "device")?,
        name: get_string(m, "name")?,
    })
}

fn get_dev(m: &Map<String, Value>, k: &str) -> Result<Dev> {
    dev_of(as_obj(get(m, k)?)?)
}

fn hub_ref_of(m: &Map<String, Value>) -> Result<HubRef> {
    Ok(HubRef {
        address: get_string(m, "address")?,
        ssh_fp: get_32(m, "ssh_fp")?,
        generation: get_u64(m, "generation")?,
        prev: get_opt(m, "prev", |v| hex_of(v, "prev"))?,
    })
}

fn get_hub_ref(m: &Map<String, Value>, k: &str) -> Result<HubRef> {
    hub_ref_of(as_obj(get(m, k)?)?)
}

fn approver_of(v: &Value) -> Result<Approver> {
    match v {
        Value::String(s) if s == "any" => Ok(Approver::Any),
        Value::Object(m) if m.len() == 1 => Ok(Approver::Device(get_string(m, "device")?)),
        _ => bail!("approver must be \"any\" or {{\"device\":..}}"),
    }
}

fn argon2_of(m: &Map<String, Value>) -> Result<Argon2Profile> {
    Ok(Argon2Profile {
        m_kib: get_u32(m, "m_kib")?,
        t: get_u32(m, "t")?,
        p: get_u32(m, "p")?,
    })
}

fn get_ids(m: &Map<String, Value>, k: &str) -> Result<Vec<DomainId>> {
    get_scalars(m, k, id_of)
}

fn get_hashes(m: &Map<String, Value>, k: &str) -> Result<Vec<[u8; 32]>> {
    get_scalars(m, k, hex_of::<32>)
}

fn get_cuts(m: &Map<String, Value>, k: &str) -> Result<Vec<Cut>> {
    get_list(m, k, cut_of)
}

fn get_grants(m: &Map<String, Value>, k: &str) -> Result<Vec<Grant>> {
    get_list(m, k, |g| {
        Ok(Grant {
            device: get_string(g, "device")?,
            wrapped: get_bytes(g, "wrapped")?,
        })
    })
}

fn get_history_links(m: &Map<String, Value>, k: &str) -> Result<Vec<HistoryLink>> {
    get_list(m, k, |l| {
        Ok(HistoryLink {
            epoch: get_u64(l, "epoch")?,
            wrapped: get_bytes(l, "wrapped")?,
        })
    })
}

fn rotate_of(m: &Map<String, Value>) -> Result<ShareKeyRotateBody> {
    Ok(ShareKeyRotateBody {
        share: get_id(m, "share")?,
        key_epoch: get_u64(m, "key_epoch")?,
        key_id: get_32(m, "key_id")?,
        prev_key_id: get_opt(m, "prev_key_id", |v| hex_of(v, "prev_key_id"))?,
        basis: get_grant_ref(m, "basis")?,
        seen: get_list(m, "seen", |s| {
            Ok(SeenHead {
                device: get_string(s, "device")?,
                seq: get_u64(s, "seq")?,
                op: get_32(s, "op")?,
            })
        })?,
        cause: {
            let c = get_string(m, "cause")?;
            RotateCause::parse(&c).ok_or_else(|| anyhow!("unknown rotate cause {c}"))?
        },
        cuts: get_cuts(m, "cuts")?,
        recipients: get_scalars(m, "recipients", str_of)?,
        grants: get_grants(m, "grants")?,
        history_links: get_history_links(m, "history_links")?,
    })
}

fn get_role(m: &Map<String, Value>, k: &str) -> Result<Role> {
    let r = get_string(m, k)?;
    Role::parse(&r).ok_or_else(|| anyhow!("unknown role {r}"))
}

/// Reads `{"<Variant>":{...}}`. An unknown variant is a decode error.
pub fn decode(v: &Value) -> Result<TeamOp> {
    let outer = as_obj(v)?;
    ensure!(outer.len() == 1, "team body must hold exactly one variant");
    let (name, inner) = outer.iter().next().expect("one entry");
    let m = as_obj(inner)?;
    Ok(match name.as_str() {
        "TeamCreate" => TeamOp::TeamCreate {
            team: get_id(m, "team")?,
            nonce: get_16(m, "nonce")?,
            name: get_string(m, "name")?,
            preset: {
                let p = get_string(m, "preset")?;
                Preset::parse(&p).ok_or_else(|| anyhow!("unknown preset {p}"))?
            },
            k: get_u8(m, "k")?,
            min_format: get_u16(m, "min_format")?,
            owner: get_dev(m, "owner")?,
            relay: get_dev_pub(m, "relay")?,
            hub: get_hub_ref(m, "hub")?,
        },
        "MemberAdd" => TeamOp::MemberAdd {
            member: get_id(m, "member")?,
            device: get_dev_pub(m, "device")?,
            name: get_string(m, "name")?,
            role: get_role(m, "role")?,
            invite: get_opt(m, "invite", |v| id_of(v, "invite"))?,
            spaces: get_ids(m, "spaces")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "MemberRemove" => TeamOp::MemberRemove {
            member: get_id(m, "member")?,
            cuts: get_cuts(m, "cuts")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "MemberRoleSet" => TeamOp::MemberRoleSet {
            member: get_id(m, "member")?,
            role: get_role(m, "role")?,
            devices: get_list(m, "devices", |d| {
                Ok(RoleBoundary {
                    device: get_string(d, "device")?,
                    effective_after_seq: get_u64(d, "effective_after_seq")?,
                })
            })?,
            target_basis: get_opt(m, "target_basis", |v| grant_ref_of(as_obj(v)?))?,
            target_role_basis: get_grant_ref(m, "target_role_basis")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "MemberDeviceAdd" => TeamOp::MemberDeviceAdd {
            member: get_id(m, "member")?,
            device: get_dev_pub(m, "device")?,
            name: get_string(m, "name")?,
            via_recovery: get_bool(m, "via_recovery")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "MemberRecoveryRegister" => TeamOp::MemberRecoveryRegister {
            member: get_id(m, "member")?,
            recovery: get_dev_pub(m, "recovery")?,
            argon2: argon2_of(as_obj(get(m, "argon2")?)?)?,
            basis: get_grant_ref(m, "basis")?,
        },
        "MemberRecoveryReplace" => TeamOp::MemberRecoveryReplace {
            member: get_id(m, "member")?,
            recovery: get_opt(m, "recovery", |v| dev_pub_of(as_obj(v)?))?,
            argon2: get_opt(m, "argon2", |v| argon2_of(as_obj(v)?))?,
            basis: get_grant_ref(m, "basis")?,
        },
        "RecoveryReject" => TeamOp::RecoveryReject {
            cut_hash: get_32(m, "cut_hash")?,
        },
        "HostPin" => TeamOp::HostPin {
            host_uid: get_uid(m, "host_uid")?,
            fp: get_32(m, "fp")?,
        },
        "ExposureAck" => TeamOp::ExposureAck {
            removal: get_32(m, "removal")?,
            cred_ids: get_hashes(m, "cred_ids")?,
            reason: get_string(m, "reason")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "OwnerTransfer" => TeamOp::OwnerTransfer {
            new_owner: get_id(m, "new_owner")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "OwnerTransferPropose" => TeamOp::OwnerTransferPropose {
            new_owner: get_id(m, "new_owner")?,
            owner_seen: get_list(m, "owner_seen", |s| {
                Ok(SeqSeen {
                    device: get_string(s, "device")?,
                    seq: get_u64(s, "seq")?,
                })
            })?,
            basis: get_grant_ref(m, "basis")?,
        },
        "OwnerTransferConfirm" => TeamOp::OwnerTransferConfirm {
            propose: get_32(m, "propose")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "OwnerTransferCancel" => TeamOp::OwnerTransferCancel {
            propose: get_32(m, "propose")?,
        },
        "InviteCreate" => TeamOp::InviteCreate {
            invite: get_id(m, "invite")?,
            approver: approver_of(get(m, "approver")?)?,
            role: get_role(m, "role")?,
            spaces: get_ids(m, "spaces")?,
            for_member: get_opt(m, "for_member", |v| id_of(v, "for_member"))?,
            expiry: get_i64(m, "expiry")?,
            ssh_pub: get_32(m, "ssh_pub")?,
            label: get_string(m, "label")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "InviteRevoke" => TeamOp::InviteRevoke {
            invite: get_id(m, "invite")?,
        },
        "HubKey" => TeamOp::HubKey {
            hub: get_hub_ref(m, "hub")?,
            relay: get_dev_pub(m, "relay")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "ShareCreate" => TeamOp::ShareCreate {
            share: get_id(m, "share")?,
            nonce: get_16(m, "nonce")?,
            name: get_string(m, "name")?,
            creds: {
                let c = get_string(m, "creds")?;
                CredsMode::parse(&c).ok_or_else(|| anyhow!("unknown creds mode {c}"))?
            },
            relay: get_dev_pub(m, "relay")?,
            creator: get_dev(m, "creator")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "ShareCredsEnable" => TeamOp::ShareCredsEnable {
            share: get_id(m, "share")?,
            rotate: rotate_of(as_obj(get(m, "rotate")?)?)?,
            basis: get_grant_ref(m, "basis")?,
        },
        "ShareMemberAdd" => TeamOp::ShareMemberAdd {
            share: get_id(m, "share")?,
            members: get_list(m, "members", |s| {
                Ok(ShareMember {
                    member: get_id(s, "member")?,
                    device: get_dev_pub(s, "device")?,
                    name: get_string(s, "name")?,
                    role: get_role(s, "role")?,
                    invite: get_opt(s, "invite", |v| id_of(v, "invite"))?,
                })
            })?,
            history: {
                let h = get_string(m, "history")?;
                HistoryMode::parse(&h).ok_or_else(|| anyhow!("unknown history mode {h}"))?
            },
            baseline: get_32(m, "baseline")?,
            rotate: get_opt(m, "rotate", |v| rotate_of(as_obj(v)?))?,
            pending_rewrap: get_hashes(m, "pending_rewrap")?,
            history_links: get_history_links(m, "history_links")?,
            grants: get_grants(m, "grants")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "ShareMemberRemove" => TeamOp::ShareMemberRemove {
            share: get_id(m, "share")?,
            member: get_id(m, "member")?,
            cuts: get_cuts(m, "cuts")?,
            basis: get_grant_ref(m, "basis")?,
        },
        "SpacePolicySet" => TeamOp::SpacePolicySet {
            share: get_id(m, "share")?,
            allow: get_scalars(m, "allow", str_of)?,
            basis: get_grant_ref(m, "basis")?,
        },
        "TeamPolicySet" => TeamOp::TeamPolicySet {
            min_format: get_opt(m, "min_format", |v| {
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .ok_or_else(|| anyhow!("min_format must fit 16 bits"))
            })?,
            admin_cosign_k: get_opt(m, "admin_cosign_k", |v| {
                v.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| anyhow!("admin_cosign_k must fit a byte"))
            })?,
            basis: get_grant_ref(m, "basis")?,
        },
        other => bail!("unknown team op {other}"),
    })
}
