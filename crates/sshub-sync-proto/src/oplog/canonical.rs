//! Canonical op bytes (contract C2): deterministic compact JSON written by an
//! explicit, hand-ordered encoder (never by `#[derive(Serialize)]` field order).
//!
//! Header order: `device_id, seq, lamport, prev_hash, timestamp, epoch, alg,
//! body`. `prev_hash` is lowercase hex; uids are 32 lowercase hex characters;
//! every other byte string (`[u8; 32]` hashes, ciphertexts, public keys) is a
//! JSON array of numbers; `alg` is the two-byte wire form `[sig, wrap]`;
//! integers are plain literals (`u64::MAX` is `18446744073709551615`); strings
//! are raw UTF-8 with only the mandatory JSON escapes. The body is externally
//! tagged: `{"Variant":{fields in contract order}}`. Patch fields (`HostFields`
//! and friends) omit absent keys and write `null` for "cleared".
//!
//! The decoder is strict: it accepts exactly the bytes the encoder writes.

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{Map, Value};
use std::io::Write;

use super::op::*;
use crate::crypto::{AlgTag, DevicePublic};
use crate::uid::{uid_from_hex, uid_hex, Uid};

// ---------------------------------------------------------------- encoding

pub(crate) struct Obj<'a> {
    b: &'a mut Vec<u8>,
    n: usize,
}

impl<'a> Obj<'a> {
    pub(crate) fn new(b: &'a mut Vec<u8>) -> Self {
        b.push(b'{');
        Self { b, n: 0 }
    }

    pub(crate) fn key(&mut self, k: &str) -> &mut Vec<u8> {
        if self.n > 0 {
            self.b.push(b',');
        }
        self.n += 1;
        string(self.b, k);
        self.b.push(b':');
        self.b
    }

    pub(crate) fn end(self) {
        self.b.push(b'}');
    }
}

pub(crate) fn string(b: &mut Vec<u8>, s: &str) {
    serde_json::to_writer(&mut *b, s).expect("string serialises");
}

fn value(b: &mut Vec<u8>, v: &Value) {
    serde_json::to_writer(&mut *b, v).expect("value serialises");
}

/// `Vec<u8>` fields: base64 string, standard alphabet, padded.
pub(crate) fn b64(b: &mut Vec<u8>, bytes: &[u8]) {
    string(b, &b64_encode(bytes));
}

/// Fixed 32-byte fields: lowercase hex string.
pub(crate) fn hex32(b: &mut Vec<u8>, bytes: &[u8; 32]) {
    string(b, &hex_lower(bytes));
}

fn small_arr(b: &mut Vec<u8>, bytes: &[u8]) {
    b.push(b'[');
    for (i, x) in bytes.iter().enumerate() {
        if i > 0 {
            b.push(b',');
        }
        write!(b, "{x}").expect("vec write");
    }
    b.push(b']');
}

pub(crate) fn uid_str(b: &mut Vec<u8>, u: &Uid) {
    string(b, &uid_hex(u));
}

fn opt_str(b: &mut Vec<u8>, s: &Option<String>) {
    match s {
        Some(s) => string(b, s),
        None => b.extend_from_slice(b"null"),
    }
}

fn strings(b: &mut Vec<u8>, items: &[String]) {
    b.push(b'[');
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            b.push(b',');
        }
        string(b, s);
    }
    b.push(b']');
}

fn alg(b: &mut Vec<u8>, a: AlgTag) {
    small_arr(b, &a.to_bytes());
}

fn third_factor(b: &mut Vec<u8>, t: &ThirdFactor) {
    match t {
        ThirdFactor::Paper => string(b, "Paper"),
        ThirdFactor::EmailCode => string(b, "EmailCode"),
    }
}

fn head_attest(b: &mut Vec<u8>, h: &HeadAttest) {
    let mut o = Obj::new(b);
    string(o.key("device_id"), &h.device_id);
    write!(o.key("seq"), "{}", h.seq).expect("vec write");
    hex32(o.key("chain_hash"), &h.chain_hash);
    o.end();
}

fn patch_fields(b: &mut Vec<u8>, fields: &[(&'static str, Value)]) {
    let mut o = Obj::new(b);
    for (k, v) in fields {
        value(o.key(k), v);
    }
    o.end();
}

/// Variant name of a body, as it appears in the canonical form and in
/// `sync_ops.kind`.
pub fn body_name(body: &OpBody) -> &'static str {
    match body {
        OpBody::HostUpsert { .. } => "HostUpsert",
        OpBody::HostDelete { .. } => "HostDelete",
        OpBody::GroupUpsert { .. } => "GroupUpsert",
        OpBody::GroupDelete { .. } => "GroupDelete",
        OpBody::IdentityUpsert { .. } => "IdentityUpsert",
        OpBody::IdentityDelete { .. } => "IdentityDelete",
        OpBody::CredUpdate { .. } => "CredUpdate",
        OpBody::DeviceAdd { .. } => "DeviceAdd",
        OpBody::DeviceRevoke { .. } => "DeviceRevoke",
        OpBody::ShareRelease { .. } => "ShareRelease",
        OpBody::ShareGrant { .. } => "ShareGrant",
        OpBody::ShareReshareSession { .. } => "ShareReshareSession",
        OpBody::ShareStorageKey { .. } => "ShareStorageKey",
        OpBody::ShareReshareBatch { .. } => "ShareReshareBatch",
        OpBody::ShareReshareConfirmBatch { .. } => "ShareReshareConfirmBatch",
        OpBody::WrapKeyRotate { .. } => "WrapKeyRotate",
        OpBody::CertIssue { .. } => "CertIssue",
        OpBody::CertRevoke { .. } => "CertRevoke",
        OpBody::CertHostOpened { .. } => "CertHostOpened",
        OpBody::PhoneReenroll { .. } => "PhoneReenroll",
        OpBody::PhoneReenrollCancel { .. } => "PhoneReenrollCancel",
        OpBody::RecoveryAck { .. } => "RecoveryAck",
        OpBody::ModeChange { .. } => "ModeChange",
        OpBody::HeadAttest { .. } => "HeadAttest",
        OpBody::RecoveryApprove { .. } => "RecoveryApprove",
        OpBody::RedApprove { .. } => "RedApprove",
        OpBody::RedPhoneSign { .. } => "RedPhoneSign",
        OpBody::RedFactor { .. } => "RedFactor",
        OpBody::FactorRegister { .. } => "FactorRegister",
        OpBody::DeviceRoleChange { .. } => "DeviceRoleChange",
        OpBody::BulkExport { .. } => "BulkExport",
        OpBody::ExemptionSet { .. } => "ExemptionSet",
        OpBody::CertExtend { .. } => "CertExtend",
        OpBody::CertRenew { .. } => "CertRenew",
        OpBody::PhoneHandover { .. } => "PhoneHandover",
        OpBody::CheckpointPropose { .. } => "CheckpointPropose",
        OpBody::CheckpointSign { .. } => "CheckpointSign",
        OpBody::Team(_) => "Team",
    }
}

/// The `sync_ops.kind` column of a body: the variant name, except that a team op is named by its
/// `TeamOp` variant (`MemberAdd`, ...), not by the codec's body key `"Team"` (stage 1 plan 3.15 item 8).
pub fn kind_column(body: &OpBody) -> &'static str {
    match body {
        OpBody::Team(t) => t.kind(),
        other => body_name(other),
    }
}

fn body(b: &mut Vec<u8>, body: &OpBody) {
    let mut outer = Obj::new(b);
    let b = outer.key(body_name(body));
    if let OpBody::Team(t) = body {
        crate::team::canonical::encode(t, b);
        outer.end();
        return;
    }
    let mut o = Obj::new(b);
    match body {
        OpBody::HostUpsert { host_uid, fields } => {
            uid_str(o.key("host_uid"), host_uid);
            patch_fields(o.key("fields"), &host_field_values(fields));
        }
        OpBody::GroupUpsert { group_uid, fields } => {
            uid_str(o.key("group_uid"), group_uid);
            patch_fields(o.key("fields"), &group_field_values(fields));
        }
        OpBody::IdentityUpsert {
            identity_uid,
            fields,
        } => {
            uid_str(o.key("identity_uid"), identity_uid);
            patch_fields(o.key("fields"), &identity_field_values(fields));
        }
        OpBody::HostDelete { host_uid } => uid_str(o.key("host_uid"), host_uid),
        OpBody::GroupDelete { group_uid } => uid_str(o.key("group_uid"), group_uid),
        OpBody::IdentityDelete { identity_uid } => uid_str(o.key("identity_uid"), identity_uid),
        OpBody::CredUpdate {
            host_uid,
            ciphertext,
            wrapped_shares,
        } => {
            uid_str(o.key("host_uid"), host_uid);
            b64(o.key("ciphertext"), ciphertext);
            let b = o.key("wrapped_shares");
            b.push(b'[');
            for (i, s) in wrapped_shares.iter().enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                let mut so = Obj::new(b);
                string(so.key("recipient"), &s.recipient);
                alg(so.key("alg"), s.alg);
                b64(so.key("sealed"), &s.sealed);
                so.end();
            }
            b.push(b']');
        }
        OpBody::DeviceAdd {
            device,
            name,
            role,
            attendance,
            kind,
            verified_by,
        } => {
            let mut d = Obj::new(o.key("device"));
            hex32(d.key("ed25519_pub"), &device.ed25519_pub);
            hex32(d.key("x25519_pub"), &device.x25519_pub);
            b64(d.key("mlkem_pub"), &device.mlkem_pub);
            d.end();
            string(o.key("name"), name);
            string(o.key("role"), role_str(*role));
            string(o.key("attendance"), attendance_str(*attendance));
            string(o.key("kind"), kind_str(*kind));
            string(
                o.key("verified_by"),
                match verified_by {
                    VerifiedBy::Sas => "Sas",
                    VerifiedBy::SshHostKey => "SshHostKey",
                },
            );
        }
        OpBody::DeviceRevoke { device_id } => string(o.key("device_id"), device_id),
        OpBody::ShareRelease {
            host_uid,
            request_id,
            requester,
            eph_x25519_pub,
        } => {
            uid_str(o.key("host_uid"), host_uid);
            write!(o.key("request_id"), "{request_id}").expect("vec write");
            string(o.key("requester"), requester);
            hex32(o.key("eph_x25519_pub"), eph_x25519_pub);
        }
        OpBody::ShareGrant {
            host_uid,
            request_id,
            requester,
            epoch,
            sealed,
        } => {
            uid_str(o.key("host_uid"), host_uid);
            write!(o.key("request_id"), "{request_id}").expect("vec write");
            string(o.key("requester"), requester);
            write!(o.key("epoch"), "{epoch}").expect("vec write");
            b64(o.key("sealed"), sealed);
        }
        OpBody::ShareReshareSession { epoch, to, sealed } => {
            write!(o.key("epoch"), "{epoch}").expect("vec write");
            string(o.key("to"), to);
            b64(o.key("sealed"), sealed);
        }
        OpBody::ShareStorageKey { epoch, sealed } => {
            write!(o.key("epoch"), "{epoch}").expect("vec write");
            b64(o.key("sealed"), sealed);
        }
        OpBody::ShareReshareBatch {
            epoch,
            new_holders,
            items,
        } => {
            write!(o.key("epoch"), "{epoch}").expect("vec write");
            strings(o.key("new_holders"), new_holders);
            let b = o.key("items");
            b.push(b'[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                let mut io = Obj::new(b);
                uid_str(io.key("host_uid"), &it.host_uid);
                let sb = io.key("sub_shares");
                sb.push(b'[');
                for (j, (dev, bytes)) in it.sub_shares.iter().enumerate() {
                    if j > 0 {
                        sb.push(b',');
                    }
                    sb.push(b'[');
                    string(sb, dev);
                    sb.push(b',');
                    b64(sb, bytes);
                    sb.push(b']');
                }
                sb.push(b']');
                let cb = io.key("commitments");
                cb.push(b'[');
                for (j, c) in it.commitments.iter().enumerate() {
                    if j > 0 {
                        cb.push(b',');
                    }
                    b64(cb, c);
                }
                cb.push(b']');
                io.end();
            }
            b.push(b']');
        }
        OpBody::ShareReshareConfirmBatch { epoch, items } => {
            write!(o.key("epoch"), "{epoch}").expect("vec write");
            let b = o.key("items");
            b.push(b'[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                let mut io = Obj::new(b);
                uid_str(io.key("host_uid"), &it.host_uid);
                b64(io.key("sealed_share"), &it.sealed_share);
                io.end();
            }
            b.push(b']');
        }
        OpBody::WrapKeyRotate {
            device_id,
            wrap_epoch,
            x25519_pub,
            mlkem_pub,
        } => {
            string(o.key("device_id"), device_id);
            write!(o.key("wrap_epoch"), "{wrap_epoch}").expect("vec write");
            hex32(o.key("x25519_pub"), x25519_pub);
            b64(o.key("mlkem_pub"), mlkem_pub);
        }
        OpBody::CertIssue {
            device_id,
            scope,
            expiry,
            max_new_hosts_per_day,
            epoch_lo,
            epoch_hi,
        } => {
            string(o.key("device_id"), device_id);
            let mut s = Obj::new(o.key("scope"));
            match scope {
                CertScope::Group(g) => uid_str(s.key("Group"), g),
                CertScope::Hosts(hosts) => {
                    let b = s.key("Hosts");
                    b.push(b'[');
                    for (i, h) in hosts.iter().enumerate() {
                        if i > 0 {
                            b.push(b',');
                        }
                        uid_str(b, h);
                    }
                    b.push(b']');
                }
            }
            s.end();
            write!(o.key("expiry"), "{expiry}").expect("vec write");
            write!(o.key("max_new_hosts_per_day"), "{max_new_hosts_per_day}").expect("vec write");
            write!(o.key("epoch_lo"), "{epoch_lo}").expect("vec write");
            write!(o.key("epoch_hi"), "{epoch_hi}").expect("vec write");
        }
        OpBody::CertRevoke { cert_id } => hex32(o.key("cert_id"), cert_id),
        OpBody::CertHostOpened { cert_id, host_uid } => {
            hex32(o.key("cert_id"), cert_id);
            uid_str(o.key("host_uid"), host_uid);
        }
        OpBody::PhoneReenroll {
            initiated_at,
            signers,
            via_paper,
            third_factor: tf,
            liveness,
            paper_sig,
        } => {
            write!(o.key("initiated_at"), "{initiated_at}").expect("vec write");
            strings(o.key("signers"), signers);
            write!(o.key("via_paper"), "{via_paper}").expect("vec write");
            third_factor(o.key("third_factor"), tf);
            let b = o.key("liveness");
            b.push(b'[');
            for (i, h) in liveness.iter().enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                head_attest(b, h);
            }
            b.push(b']');
            let b = o.key("paper_sig");
            match paper_sig {
                Some(sig) => string(b, &hex_lower(sig)),
                None => b.extend_from_slice(b"null"),
            }
        }
        OpBody::RecoveryApprove { reenroll_hash } => hex32(o.key("reenroll_hash"), reenroll_hash),
        OpBody::RedApprove { op_hash } | OpBody::RedPhoneSign { op_hash } => {
            hex32(o.key("op_hash"), op_hash)
        }
        OpBody::RedFactor {
            op_hash,
            factor,
            sig,
        } => {
            hex32(o.key("op_hash"), op_hash);
            third_factor(o.key("factor"), factor);
            string(o.key("sig"), &hex_lower(sig));
        }
        OpBody::FactorRegister {
            factor,
            public,
            sealed,
            salt,
            sender,
        } => {
            third_factor(o.key("factor"), factor);
            hex32(o.key("public"), public);
            b64(o.key("sealed"), sealed);
            string(o.key("salt"), &hex_lower(salt));
            opt_str(o.key("sender"), sender);
        }
        OpBody::ExemptionSet { device_id, slot } => {
            string(o.key("device_id"), device_id);
            let b = o.key("slot");
            match slot {
                None => b.extend_from_slice(b"null"),
                Some(p) => {
                    let mut d = Obj::new(b);
                    hex32(d.key("ed25519_pub"), &p.ed25519_pub);
                    hex32(d.key("x25519_pub"), &p.x25519_pub);
                    b64(d.key("mlkem_pub"), &p.mlkem_pub);
                    d.end();
                }
            }
        }
        OpBody::CertExtend {
            cert_id,
            extra_hosts,
        } => {
            hex32(o.key("cert_id"), cert_id);
            write!(o.key("extra_hosts"), "{extra_hosts}").expect("vec write");
        }
        OpBody::CertRenew { cert_id, expiry } => {
            hex32(o.key("cert_id"), cert_id);
            write!(o.key("expiry"), "{expiry}").expect("vec write");
        }
        OpBody::PhoneHandover { new_phone, name } => {
            let mut d = Obj::new(o.key("new_phone"));
            hex32(d.key("ed25519_pub"), &new_phone.ed25519_pub);
            hex32(d.key("x25519_pub"), &new_phone.x25519_pub);
            b64(d.key("mlkem_pub"), &new_phone.mlkem_pub);
            d.end();
            string(o.key("name"), name);
        }
        OpBody::DeviceRoleChange { device_id, to } => {
            string(o.key("device_id"), device_id);
            string(o.key("to"), role_str(*to));
        }
        OpBody::BulkExport {
            requester,
            window_secs,
        } => {
            string(o.key("requester"), requester);
            write!(o.key("window_secs"), "{window_secs}").expect("vec write");
        }
        OpBody::CheckpointPropose {
            cut,
            state_hash,
            state_len,
            prev_checkpoint,
            required,
        } => {
            let b = o.key("cut");
            b.push(b'[');
            for (i, c) in cut.iter().enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                let mut co = Obj::new(b);
                string(co.key("device_id"), &c.device_id);
                write!(co.key("seq"), "{}", c.seq).expect("vec write");
                hex32(co.key("op_hash"), &c.op_hash);
                write!(co.key("lamport"), "{}", c.lamport).expect("vec write");
                co.end();
            }
            b.push(b']');
            hex32(o.key("state_hash"), state_hash);
            write!(o.key("state_len"), "{state_len}").expect("vec write");
            hex32(o.key("prev_checkpoint"), prev_checkpoint);
            strings(o.key("required"), required);
        }
        OpBody::CheckpointSign { proposal_hash } => hex32(o.key("proposal_hash"), proposal_hash),
        OpBody::PhoneReenrollCancel {
            reenroll_hash,
            by_phone,
            third_factor: tf,
        } => {
            hex32(o.key("reenroll_hash"), reenroll_hash);
            write!(o.key("by_phone"), "{by_phone}").expect("vec write");
            let b = o.key("third_factor");
            match tf {
                Some(t) => third_factor(b, t),
                None => b.extend_from_slice(b"null"),
            }
        }
        OpBody::RecoveryAck {
            reenroll_hash,
            seen_at,
        } => {
            hex32(o.key("reenroll_hash"), reenroll_hash);
            write!(o.key("seen_at"), "{seen_at}").expect("vec write");
        }
        OpBody::ModeChange {
            to,
            migrated_on,
            cosigner,
        } => {
            string(
                o.key("to"),
                match to {
                    CredMode::Vault => "Vault",
                    CredMode::Quorum => "Quorum",
                },
            );
            string(o.key("migrated_on"), migrated_on);
            opt_str(o.key("cosigner"), cosigner);
        }
        OpBody::HeadAttest {
            device_id,
            seq,
            chain_hash,
        } => {
            string(o.key("device_id"), device_id);
            write!(o.key("seq"), "{seq}").expect("vec write");
            hex32(o.key("chain_hash"), chain_hash);
        }
        OpBody::Team(_) => unreachable!("team bodies are encoded before the match"),
    }
    o.end();
    outer.end();
}

fn role_str(r: DeviceRole) -> &'static str {
    match r {
        DeviceRole::Holder => "Holder",
        DeviceRole::Mirror => "Mirror",
    }
}

fn kind_str(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Terminal => "Terminal",
        DeviceKind::Phone => "Phone",
    }
}

fn attendance_str(a: Attendance) -> &'static str {
    match a {
        Attendance::Attended => "Attended",
        Attendance::Unattended => "Unattended",
    }
}

/// The canonical bytes of `op`: everything except the signature.
pub fn encode_op(op: &Op) -> Vec<u8> {
    let mut b = Vec::with_capacity(256);
    let mut o = Obj::new(&mut b);
    string(o.key("device_id"), &op.device_id);
    write!(o.key("seq"), "{}", op.seq).expect("vec write");
    write!(o.key("lamport"), "{}", op.lamport).expect("vec write");
    string(o.key("prev_hash"), &hex_lower(&op.prev_hash));
    write!(o.key("timestamp"), "{}", op.timestamp).expect("vec write");
    write!(o.key("epoch"), "{}", op.epoch).expect("vec write");
    if let Some(d) = &op.domain {
        string(o.key("domain"), &hex_lower(d));
    }
    alg(o.key("alg"), op.alg);
    body(o.key("body"), &op.body);
    o.end();
    b
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ------------------------------------------------------- field value lists

fn opt_value<T>(
    out: &mut Vec<(&'static str, Value)>,
    k: &'static str,
    v: &Option<Option<T>>,
    f: impl Fn(&T) -> Value,
) {
    if let Some(inner) = v {
        out.push((k, inner.as_ref().map_or(Value::Null, f)));
    }
}

fn req_value<T>(
    out: &mut Vec<(&'static str, Value)>,
    k: &'static str,
    v: &Option<T>,
    f: impl Fn(&T) -> Value,
) {
    if let Some(v) = v {
        out.push((k, f(v)));
    }
}

// Matches the `Fn(&T)` shape of `req_value`/`opt_value` for `T = String`.
#[allow(clippy::ptr_arg)]
fn s(v: &String) -> Value {
    Value::String(v.clone())
}

fn u(v: &Uid) -> Value {
    Value::String(uid_hex(v))
}

/// Present fields of a host patch as `(name, JSON value)` in encoding order.
/// The same pairs are what the register table stores.
pub fn host_field_values(f: &HostFields) -> Vec<(&'static str, Value)> {
    let mut o = Vec::new();
    req_value(&mut o, "name", &f.name, s);
    opt_value(&mut o, "label", &f.label, s);
    req_value(&mut o, "address", &f.address, s);
    opt_value(&mut o, "port", &f.port, |p| Value::from(*p));
    opt_value(&mut o, "username", &f.username, s);
    opt_value(&mut o, "proxy_jump", &f.proxy_jump, s);
    opt_value(&mut o, "forward_agent", &f.forward_agent, |v| {
        Value::Bool(*v)
    });
    opt_value(&mut o, "remote_command", &f.remote_command, s);
    opt_value(&mut o, "transport", &f.transport, s);
    opt_value(&mut o, "environment", &f.environment, s);
    opt_value(&mut o, "os_icon", &f.os_icon, s);
    req_value(&mut o, "tags", &f.tags, |t| {
        Value::Array(t.iter().map(s).collect())
    });
    opt_value(&mut o, "notes", &f.notes, s);
    req_value(&mut o, "favorite", &f.favorite, |v| Value::Bool(*v));
    opt_value(&mut o, "secret_lookup", &f.secret_lookup, s);
    req_value(&mut o, "has_password", &f.has_password, |v| Value::Bool(*v));
    req_value(&mut o, "group_uids", &f.group_uids, |g| {
        Value::Array(g.iter().map(u).collect())
    });
    opt_value(&mut o, "identity_uid", &f.identity_uid, u);
    o
}

pub fn group_field_values(f: &GroupFields) -> Vec<(&'static str, Value)> {
    let mut o = Vec::new();
    req_value(&mut o, "name", &f.name, s);
    opt_value(&mut o, "default_identity_uid", &f.default_identity_uid, u);
    opt_value(&mut o, "default_username", &f.default_username, s);
    opt_value(&mut o, "default_port", &f.default_port, |p| Value::from(*p));
    opt_value(&mut o, "default_proxy_jump", &f.default_proxy_jump, s);
    opt_value(&mut o, "default_transport", &f.default_transport, s);
    opt_value(
        &mut o,
        "default_forward_agent",
        &f.default_forward_agent,
        |v| Value::Bool(*v),
    );
    opt_value(&mut o, "parent_uid", &f.parent_uid, u);
    o
}

pub fn identity_field_values(f: &IdentityFields) -> Vec<(&'static str, Value)> {
    let mut o = Vec::new();
    req_value(&mut o, "name", &f.name, s);
    opt_value(&mut o, "username", &f.username, s);
    req_value(&mut o, "has_password", &f.has_password, |v| Value::Bool(*v));
    o
}

// ---------------------------------------------------------------- decoding

pub fn decode_op(bytes: &[u8], signature: [u8; 64]) -> Result<Op> {
    let v: Value = serde_json::from_slice(bytes).context("op is not JSON")?;
    let m = as_obj(&v)?;
    let op = Op {
        device_id: get_string(m, "device_id")?,
        seq: get_u64(m, "seq")?,
        lamport: get_u64(m, "lamport")?,
        prev_hash: {
            let h = get_string(m, "prev_hash")?;
            ensure!(
                h.len() == 64
                    && h.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                "prev_hash must be 64 lowercase hex characters"
            );
            let mut out = [0u8; 32];
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
            }
            out
        },
        timestamp: get_i64(m, "timestamp")?,
        epoch: get_u64(m, "epoch")?,
        alg: { get_alg(m, "alg")? },
        domain: match m.get("domain") {
            None => None,
            Some(v) => {
                let s = str_of(v, "domain")?;
                Some(
                    crate::team::DomainId::parse(&s)
                        .map_err(|e| anyhow!("domain: {e}"))?
                        .0,
                )
            }
        },
        // `domain` sits between `epoch` and `alg` in the bytes; the strict re-encode below refuses it anywhere else.
        body: decode_body(get(m, "body")?)?,
        signature,
    };
    ensure!(
        encode_op(&op) == bytes,
        "op bytes are not in canonical form"
    );
    Ok(op)
}

pub(crate) fn as_obj(v: &Value) -> Result<&Map<String, Value>> {
    v.as_object().ok_or_else(|| anyhow!("expected an object"))
}

pub(crate) fn get<'a>(m: &'a Map<String, Value>, k: &str) -> Result<&'a Value> {
    m.get(k).ok_or_else(|| anyhow!("missing field {k}"))
}

pub(crate) fn get_string(m: &Map<String, Value>, k: &str) -> Result<String> {
    str_of(get(m, k)?, k)
}

pub(crate) fn str_of(v: &Value, k: &str) -> Result<String> {
    v.as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("{k} must be a string"))
}

pub(crate) fn get_u64(m: &Map<String, Value>, k: &str) -> Result<u64> {
    get(m, k)?
        .as_u64()
        .ok_or_else(|| anyhow!("{k} must be an unsigned integer"))
}

pub(crate) fn get_i64(m: &Map<String, Value>, k: &str) -> Result<i64> {
    get(m, k)?
        .as_i64()
        .ok_or_else(|| anyhow!("{k} must be an integer"))
}

pub(crate) fn get_bool(m: &Map<String, Value>, k: &str) -> Result<bool> {
    get(m, k)?
        .as_bool()
        .ok_or_else(|| anyhow!("{k} must be a boolean"))
}

/// Base64 string to bytes (the encoder's form is re-checked by the strict
/// round trip, so padding and alphabet quirks cannot slip through).
fn bytes_of(v: &Value, k: &str) -> Result<Vec<u8>> {
    b64_decode(
        v.as_str()
            .ok_or_else(|| anyhow!("{k} must be a base64 string"))?,
    )
    .ok_or_else(|| anyhow!("{k} is not valid base64"))
}

pub(crate) fn get_bytes(m: &Map<String, Value>, k: &str) -> Result<Vec<u8>> {
    bytes_of(get(m, k)?, k)
}

pub(crate) fn get_32(m: &Map<String, Value>, k: &str) -> Result<[u8; 32]> {
    let h = get_string(m, k)?;
    ensure!(
        h.len() == 64
            && h.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "{k} must be 64 lowercase hex characters"
    );
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

fn get_64(v: &Value) -> Result<[u8; 64]> {
    let h = v
        .as_str()
        .ok_or_else(|| anyhow!("paper_sig must be a hex string"))?;
    ensure!(
        h.len() == 128
            && h.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "paper_sig must be 128 lowercase hex characters"
    );
    let mut out = [0u8; 64];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

fn get_alg(m: &Map<String, Value>, k: &str) -> Result<AlgTag> {
    let a: [u8; 2] = get(m, k)?
        .as_array()
        .ok_or_else(|| anyhow!("{k} must be a two byte array"))?
        .iter()
        .map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok()))
        .collect::<Option<Vec<u8>>>()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| anyhow!("{k} must be two bytes"))?;
    AlgTag::from_bytes(a)
}

/// Standard alphabet, padded (RFC 4648 section 4).
pub fn b64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// Strict: the standard engine requires canonical padding and rejects
/// whitespace, other alphabets and non-zero trailing bits.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn uid_of(v: &Value, k: &str) -> Result<Uid> {
    uid_from_hex(
        v.as_str()
            .ok_or_else(|| anyhow!("{k} must be a uid string"))?,
    )
    .ok_or_else(|| anyhow!("{k} must be 32 lowercase hex characters"))
}

pub(crate) fn get_uid(m: &Map<String, Value>, k: &str) -> Result<Uid> {
    uid_of(get(m, k)?, k)
}

fn get_strings(m: &Map<String, Value>, k: &str) -> Result<Vec<String>> {
    strings_of(get(m, k)?, k)
}

fn strings_of(v: &Value, k: &str) -> Result<Vec<String>> {
    v.as_array()
        .ok_or_else(|| anyhow!("{k} must be an array"))?
        .iter()
        .map(|x| str_of(x, k))
        .collect()
}

pub(crate) fn get_array<'a>(m: &'a Map<String, Value>, k: &str) -> Result<&'a Vec<Value>> {
    get(m, k)?
        .as_array()
        .ok_or_else(|| anyhow!("{k} must be an array"))
}

fn opt_string(m: &Map<String, Value>, k: &str) -> Result<Option<String>> {
    match get(m, k)? {
        Value::Null => Ok(None),
        v => Ok(Some(str_of(v, k)?)),
    }
}

fn third_factor_of(v: &Value) -> Result<ThirdFactor> {
    match v {
        Value::String(s) if s == "Paper" => Ok(ThirdFactor::Paper),
        Value::String(s) if s == "EmailCode" => Ok(ThirdFactor::EmailCode),
        _ => bail!("unknown third factor"),
    }
}

fn decode_body(v: &Value) -> Result<OpBody> {
    let outer = as_obj(v)?;
    ensure!(outer.len() == 1, "body must hold exactly one variant");
    let (name, inner) = outer.iter().next().expect("one entry");
    let m = as_obj(inner)?;
    Ok(match name.as_str() {
        "HostUpsert" => OpBody::HostUpsert {
            host_uid: get_uid(m, "host_uid")?,
            fields: host_fields_of(as_obj(get(m, "fields")?)?)?,
        },
        "HostDelete" => OpBody::HostDelete {
            host_uid: get_uid(m, "host_uid")?,
        },
        "GroupUpsert" => OpBody::GroupUpsert {
            group_uid: get_uid(m, "group_uid")?,
            fields: group_fields_of(as_obj(get(m, "fields")?)?)?,
        },
        "GroupDelete" => OpBody::GroupDelete {
            group_uid: get_uid(m, "group_uid")?,
        },
        "IdentityUpsert" => OpBody::IdentityUpsert {
            identity_uid: get_uid(m, "identity_uid")?,
            fields: identity_fields_of(as_obj(get(m, "fields")?)?)?,
        },
        "IdentityDelete" => OpBody::IdentityDelete {
            identity_uid: get_uid(m, "identity_uid")?,
        },
        "CredUpdate" => OpBody::CredUpdate {
            host_uid: get_uid(m, "host_uid")?,
            ciphertext: get_bytes(m, "ciphertext")?,
            wrapped_shares: get_array(m, "wrapped_shares")?
                .iter()
                .map(|s| {
                    let s = as_obj(s)?;
                    Ok(WrappedShare {
                        recipient: get_string(s, "recipient")?,
                        alg: get_alg(s, "alg")?,
                        sealed: get_bytes(s, "sealed")?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        "DeviceAdd" => {
            let d = as_obj(get(m, "device")?)?;
            OpBody::DeviceAdd {
                device: DevicePublic {
                    ed25519_pub: get_32(d, "ed25519_pub")?,
                    x25519_pub: get_32(d, "x25519_pub")?,
                    mlkem_pub: get_bytes(d, "mlkem_pub")?,
                },
                name: get_string(m, "name")?,
                role: match get_string(m, "role")?.as_str() {
                    "Holder" => DeviceRole::Holder,
                    "Mirror" => DeviceRole::Mirror,
                    r => bail!("unknown role {r}"),
                },
                attendance: match get_string(m, "attendance")?.as_str() {
                    "Attended" => Attendance::Attended,
                    "Unattended" => Attendance::Unattended,
                    a => bail!("unknown attendance {a}"),
                },
                kind: match get_string(m, "kind")?.as_str() {
                    "Terminal" => DeviceKind::Terminal,
                    "Phone" => DeviceKind::Phone,
                    k => bail!("unknown device kind {k}"),
                },
                verified_by: match get_string(m, "verified_by")?.as_str() {
                    "Sas" => VerifiedBy::Sas,
                    "SshHostKey" => VerifiedBy::SshHostKey,
                    v => bail!("unknown admission method {v}"),
                },
            }
        }
        "DeviceRevoke" => OpBody::DeviceRevoke {
            device_id: get_string(m, "device_id")?,
        },
        "ShareRelease" => OpBody::ShareRelease {
            host_uid: get_uid(m, "host_uid")?,
            request_id: get_u64(m, "request_id")?,
            requester: get_string(m, "requester")?,
            eph_x25519_pub: get_32(m, "eph_x25519_pub")?,
        },
        "ShareGrant" => OpBody::ShareGrant {
            host_uid: get_uid(m, "host_uid")?,
            request_id: get_u64(m, "request_id")?,
            requester: get_string(m, "requester")?,
            epoch: get_u64(m, "epoch")?,
            sealed: get_bytes(m, "sealed")?,
        },
        "ShareReshareSession" => OpBody::ShareReshareSession {
            epoch: get_u64(m, "epoch")?,
            to: get_string(m, "to")?,
            sealed: get_bytes(m, "sealed")?,
        },
        "ShareStorageKey" => OpBody::ShareStorageKey {
            epoch: get_u64(m, "epoch")?,
            sealed: get_bytes(m, "sealed")?,
        },
        "ShareReshareBatch" => OpBody::ShareReshareBatch {
            epoch: get_u64(m, "epoch")?,
            new_holders: get_strings(m, "new_holders")?,
            items: get_array(m, "items")?
                .iter()
                .map(|it| {
                    let it = as_obj(it)?;
                    Ok(ReshareItem {
                        host_uid: get_uid(it, "host_uid")?,
                        sub_shares: get_array(it, "sub_shares")?
                            .iter()
                            .map(|p| match p.as_array().map(Vec::as_slice) {
                                Some([d, b]) => {
                                    Ok((str_of(d, "sub_shares")?, bytes_of(b, "sub_shares")?))
                                }
                                _ => bail!("sub_shares entries are [device, base64] pairs"),
                            })
                            .collect::<Result<_>>()?,
                        commitments: get_array(it, "commitments")?
                            .iter()
                            .map(|c| bytes_of(c, "commitments"))
                            .collect::<Result<_>>()?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        "ShareReshareConfirmBatch" => OpBody::ShareReshareConfirmBatch {
            epoch: get_u64(m, "epoch")?,
            items: get_array(m, "items")?
                .iter()
                .map(|it| {
                    let it = as_obj(it)?;
                    Ok(ConfirmItem {
                        host_uid: get_uid(it, "host_uid")?,
                        sealed_share: get_bytes(it, "sealed_share")?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        "WrapKeyRotate" => OpBody::WrapKeyRotate {
            device_id: get_string(m, "device_id")?,
            wrap_epoch: get_u64(m, "wrap_epoch")?,
            x25519_pub: get_32(m, "x25519_pub")?,
            mlkem_pub: get_bytes(m, "mlkem_pub")?,
        },
        "CertIssue" => {
            let sc = as_obj(get(m, "scope")?)?;
            ensure!(sc.len() == 1, "scope must hold exactly one variant");
            let scope = match sc.iter().next().expect("one entry") {
                (k, v) if k == "Group" => CertScope::Group(uid_of(v, "scope")?),
                (k, v) if k == "Hosts" => CertScope::Hosts(
                    v.as_array()
                        .ok_or_else(|| anyhow!("scope hosts must be an array"))?
                        .iter()
                        .map(|h| uid_of(h, "scope"))
                        .collect::<Result<_>>()?,
                ),
                _ => bail!("unknown scope"),
            };
            OpBody::CertIssue {
                device_id: get_string(m, "device_id")?,
                scope,
                expiry: get_i64(m, "expiry")?,
                max_new_hosts_per_day: u32::try_from(get_u64(m, "max_new_hosts_per_day")?)?,
                epoch_lo: get_u64(m, "epoch_lo")?,
                epoch_hi: get_u64(m, "epoch_hi")?,
            }
        }
        "CertRevoke" => OpBody::CertRevoke {
            cert_id: get_32(m, "cert_id")?,
        },
        "CertHostOpened" => OpBody::CertHostOpened {
            cert_id: get_32(m, "cert_id")?,
            host_uid: get_uid(m, "host_uid")?,
        },
        "PhoneReenroll" => OpBody::PhoneReenroll {
            initiated_at: get_i64(m, "initiated_at")?,
            signers: get_strings(m, "signers")?,
            via_paper: get_bool(m, "via_paper")?,
            third_factor: third_factor_of(get(m, "third_factor")?)?,
            paper_sig: match get(m, "paper_sig")? {
                Value::Null => None,
                v => Some(get_64(v)?),
            },
            liveness: get_array(m, "liveness")?
                .iter()
                .map(|h| {
                    let h = as_obj(h)?;
                    Ok(HeadAttest {
                        device_id: get_string(h, "device_id")?,
                        seq: get_u64(h, "seq")?,
                        chain_hash: get_32(h, "chain_hash")?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        "PhoneReenrollCancel" => OpBody::PhoneReenrollCancel {
            reenroll_hash: get_32(m, "reenroll_hash")?,
            by_phone: get_bool(m, "by_phone")?,
            third_factor: match get(m, "third_factor")? {
                Value::Null => None,
                v => Some(third_factor_of(v)?),
            },
        },
        "RedApprove" => OpBody::RedApprove {
            op_hash: get_32(m, "op_hash")?,
        },
        "RedPhoneSign" => OpBody::RedPhoneSign {
            op_hash: get_32(m, "op_hash")?,
        },
        "RedFactor" => OpBody::RedFactor {
            op_hash: get_32(m, "op_hash")?,
            factor: third_factor_of(get(m, "factor")?)?,
            sig: get_64(get(m, "sig")?)?,
        },
        "FactorRegister" => OpBody::FactorRegister {
            factor: third_factor_of(get(m, "factor")?)?,
            public: get_32(m, "public")?,
            sealed: get_bytes(m, "sealed")?,
            salt: {
                let h = get_string(m, "salt")?;
                ensure!(
                    h.len() == 32
                        && h.bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                    "salt must be 32 lowercase hex characters"
                );
                let mut out = [0u8; 16];
                for (i, byte) in out.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
                }
                out
            },
            sender: opt_string(m, "sender")?,
        },
        "ExemptionSet" => OpBody::ExemptionSet {
            device_id: get_string(m, "device_id")?,
            slot: match get(m, "slot")? {
                Value::Null => None,
                v => {
                    let d = as_obj(v)?;
                    Some(DevicePublic {
                        ed25519_pub: get_32(d, "ed25519_pub")?,
                        x25519_pub: get_32(d, "x25519_pub")?,
                        mlkem_pub: get_bytes(d, "mlkem_pub")?,
                    })
                }
            },
        },
        "CertExtend" => OpBody::CertExtend {
            cert_id: get_32(m, "cert_id")?,
            extra_hosts: u32::try_from(get_u64(m, "extra_hosts")?)?,
        },
        "CertRenew" => OpBody::CertRenew {
            cert_id: get_32(m, "cert_id")?,
            expiry: get_i64(m, "expiry")?,
        },
        "PhoneHandover" => {
            let d = as_obj(get(m, "new_phone")?)?;
            OpBody::PhoneHandover {
                new_phone: DevicePublic {
                    ed25519_pub: get_32(d, "ed25519_pub")?,
                    x25519_pub: get_32(d, "x25519_pub")?,
                    mlkem_pub: get_bytes(d, "mlkem_pub")?,
                },
                name: get_string(m, "name")?,
            }
        }
        "DeviceRoleChange" => OpBody::DeviceRoleChange {
            device_id: get_string(m, "device_id")?,
            to: match get_string(m, "to")?.as_str() {
                "Holder" => DeviceRole::Holder,
                "Mirror" => DeviceRole::Mirror,
                r => bail!("unknown role {r}"),
            },
        },
        "BulkExport" => OpBody::BulkExport {
            requester: get_string(m, "requester")?,
            window_secs: u32::try_from(get_u64(m, "window_secs")?)?,
        },
        "RecoveryApprove" => OpBody::RecoveryApprove {
            reenroll_hash: get_32(m, "reenroll_hash")?,
        },
        "CheckpointPropose" => OpBody::CheckpointPropose {
            cut: get_array(m, "cut")?
                .iter()
                .map(|c| {
                    let c = as_obj(c)?;
                    Ok(CutEntry {
                        device_id: get_string(c, "device_id")?,
                        seq: get_u64(c, "seq")?,
                        op_hash: get_32(c, "op_hash")?,
                        lamport: get_u64(c, "lamport")?,
                    })
                })
                .collect::<Result<_>>()?,
            state_hash: get_32(m, "state_hash")?,
            state_len: get_u64(m, "state_len")?,
            prev_checkpoint: get_32(m, "prev_checkpoint")?,
            required: get_strings(m, "required")?,
        },
        "CheckpointSign" => OpBody::CheckpointSign {
            proposal_hash: get_32(m, "proposal_hash")?,
        },
        "RecoveryAck" => OpBody::RecoveryAck {
            reenroll_hash: get_32(m, "reenroll_hash")?,
            seen_at: get_i64(m, "seen_at")?,
        },
        "ModeChange" => OpBody::ModeChange {
            to: match get_string(m, "to")?.as_str() {
                "Vault" => CredMode::Vault,
                "Quorum" => CredMode::Quorum,
                t => bail!("unknown mode {t}"),
            },
            migrated_on: get_string(m, "migrated_on")?,
            cosigner: opt_string(m, "cosigner")?,
        },
        "HeadAttest" => OpBody::HeadAttest {
            device_id: get_string(m, "device_id")?,
            seq: get_u64(m, "seq")?,
            chain_hash: get_32(m, "chain_hash")?,
        },
        "Team" => OpBody::Team(crate::team::canonical::decode(inner)?),
        other => bail!("unknown op body {other}"),
    })
}

/// Patch reader: absent key = `None`, `null` = `Some(None)`.
fn patch<T>(
    m: &Map<String, Value>,
    k: &str,
    f: impl Fn(&Value) -> Result<T>,
) -> Result<Option<Option<T>>> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => Ok(Some(Some(f(v)?))),
    }
}

/// Non-nullable patch field: `null` is refused.
fn req<T>(m: &Map<String, Value>, k: &str, f: impl Fn(&Value) -> Result<T>) -> Result<Option<T>> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::Null) => bail!("{k} cannot be null"),
        Some(v) => Ok(Some(f(v)?)),
    }
}

fn port_of(v: &Value) -> Result<u16> {
    v.as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| anyhow!("port must fit in u16"))
}

fn bool_of(v: &Value) -> Result<bool> {
    v.as_bool().ok_or_else(|| anyhow!("expected a boolean"))
}

fn host_fields_of(m: &Map<String, Value>) -> Result<HostFields> {
    let st = |v: &Value| str_of(v, "field");
    Ok(HostFields {
        name: req(m, "name", st)?,
        label: patch(m, "label", st)?,
        address: req(m, "address", st)?,
        port: patch(m, "port", port_of)?,
        username: patch(m, "username", st)?,
        proxy_jump: patch(m, "proxy_jump", st)?,
        forward_agent: patch(m, "forward_agent", bool_of)?,
        remote_command: patch(m, "remote_command", st)?,
        transport: patch(m, "transport", st)?,
        environment: patch(m, "environment", st)?,
        os_icon: patch(m, "os_icon", st)?,
        tags: req(m, "tags", |v| strings_of(v, "tags"))?,
        notes: patch(m, "notes", st)?,
        favorite: req(m, "favorite", bool_of)?,
        secret_lookup: patch(m, "secret_lookup", st)?,
        has_password: req(m, "has_password", bool_of)?,
        group_uids: req(m, "group_uids", |v| {
            v.as_array()
                .ok_or_else(|| anyhow!("group_uids must be an array"))?
                .iter()
                .map(|x| uid_of(x, "group_uids"))
                .collect()
        })?,
        identity_uid: patch(m, "identity_uid", |v| uid_of(v, "identity_uid"))?,
    })
}

fn group_fields_of(m: &Map<String, Value>) -> Result<GroupFields> {
    let st = |v: &Value| str_of(v, "field");
    Ok(GroupFields {
        name: req(m, "name", st)?,
        default_identity_uid: patch(m, "default_identity_uid", |v| {
            uid_of(v, "default_identity_uid")
        })?,
        default_username: patch(m, "default_username", st)?,
        default_port: patch(m, "default_port", port_of)?,
        default_proxy_jump: patch(m, "default_proxy_jump", st)?,
        default_transport: patch(m, "default_transport", st)?,
        default_forward_agent: patch(m, "default_forward_agent", bool_of)?,
        parent_uid: patch(m, "parent_uid", |v| uid_of(v, "parent_uid"))?,
    })
}

fn identity_fields_of(m: &Map<String, Value>) -> Result<IdentityFields> {
    let st = |v: &Value| str_of(v, "field");
    Ok(IdentityFields {
        name: req(m, "name", st)?,
        username: patch(m, "username", st)?,
        has_password: req(m, "has_password", bool_of)?,
    })
}
