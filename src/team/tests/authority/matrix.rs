//! The data driven authority matrix (plan 2.3 A2, design 4.3): `vectors/authority-matrix.json` is an array of rows
//!
//! ```json
//! {"name": str, "setup": "solo"|"small"|"company"|"share"|<k>, "steps": [..], "expect": [..], ..checks}
//! ```
//!
//! `setup`: a roster of that preset (an integer is the ceiling `k`), or `"share"`: a small team plus a share
//! database whose genesis `ShareCreate` the actor `owner` signed (all steps then run in the share). Actors are
//! named, created on first use (`owner` exists from the start, `@relay` is the domain's relay device); the op
//! `genesis` is the first op of the log.
//!
//! Steps (every op step takes `as` (label), `feed` (default true), `lamport`, `domain` (`"other"` | `"none"`)):
//! * `{"add": [by, who, role]}` `MemberAdd` (a one member `ShareMemberAdd` in a share); `invite`, `spaces`, `basis`.
//! * `{"add_device": [by, new_device, member_of]}` `MemberDeviceAdd`.
//! * `{"cut": [by, target]}` `MemberRemove` / `ShareMemberRemove` with one `Cut` per device of the target's member
//!   from the store; `last_seq` forces every cut point, `only: [actors]` keeps those devices, `keep_recovery`.
//! * `{"op": label, "by": actor, "body": {"Variant": {..}}}` any op; fields are symbolic (actor names for members
//!   and devices, labels for ops, names for invites, spaces and uids); a missing `basis` is the signer's grant.
//! * `{"feed": [labels], "chunk": n}` store and settle labelled ops (one settle per `chunk`, default all at once).
//! * `{"fork": [actor, seq]}`, `{"approve": label}`, `{"reject": label}`, `{"settle": true}`.
//! * `{"check": {..}}` the checks below, in the middle of a row.
//!
//! Checks (in a row, after the steps, or in a `check` step): `expect` `[{label, state: applied|void|pending, reason}]`
//! (reason: the code without `team-void:` for void, the raw reason for pending, `"*"` any void code), `counts`,
//! `winner_is_lowest_hash`, `roster` (actor -> active|cut|held|absent), `roles`, `chains`, `held` (number of
//! `team_held` rows), `hub_generation`, `invites` (name -> open|used|revoked), `spaces`, `policy_owner`.
//! A row with `"permute": "all"` is replayed in EVERY order of its stored ops (chunks of one) and must pass the same
//! checks: the state is a function of the set of ops.

use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};

use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sshub_sync_proto::limits::ARGON2_MASTER_PROFILE;
use sshub_sync_proto::oplog::{DeviceId, GroupFields, HostFields, IdentityFields, Op, OpBody};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::{uid_hex, Uid};

use super::harness::{Actor, W};
use crate::sync::crypto::DevicePublic;
use crate::sync::domain_gate::DomainKind;
use crate::team::roster::{self, MemberState};

const MATRIX: &str = include_str!("../vectors/authority-matrix.json");

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing string field {k} in {v}"))
}

fn opt_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn role_of_str(s: &str) -> Role {
    Role::parse(s).unwrap_or_else(|| panic!("unknown role {s}"))
}

/// A name (invite, space) as an 8 byte id.
fn sid(name: &str) -> DomainId {
    let h = blake3::hash(name.as_bytes());
    let mut b = [0u8; 8];
    b.copy_from_slice(&h.as_bytes()[..8]);
    DomainId(b)
}

fn ids_of(v: Option<&Value>) -> Vec<DomainId> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(sid).collect())
        .unwrap_or_default()
}

fn argon2(kind: Option<&str>) -> Argon2Profile {
    match kind {
        Some("bad") => Argon2Profile {
            m_kib: 1024,
            t: 1,
            p: 1,
        },
        _ => Argon2Profile {
            m_kib: ARGON2_MASTER_PROFILE.mem_kib,
            t: ARGON2_MASTER_PROFILE.iters,
            p: 1,
        },
    }
}

struct Run {
    name: String,
    w: W,
    actors: HashMap<String, Actor>,
    ops: HashMap<String, Op>,
    uids: HashMap<String, Uid>,
    /// Labels of ops built with `feed: false` that no `feed` step stored yet.
    unfed: Vec<String>,
}

fn start(name: &str, setup: &Value) -> Run {
    let (w, owner) = match setup {
        Value::Number(n) => W::roster_k(n.as_u64().expect("k") as u8),
        Value::String(s) => match s.as_str() {
            "solo" => W::roster(Preset::Solo),
            "small" => W::roster(Preset::Small),
            "company" => W::roster(Preset::Company),
            "share" => {
                let (r, o) = W::roster(Preset::Small);
                (W::share_of(&r, &o), o)
            }
            other => panic!("{name}: unknown setup {other}"),
        },
        other => panic!("{name}: bad setup {other}"),
    };
    let genesis = w.all_ops().pop().expect("the genesis op is stored");
    let mut ops = HashMap::new();
    ops.insert("genesis".to_string(), genesis);
    let mut actors = HashMap::new();
    actors.insert("owner".to_string(), owner);
    Run {
        name: name.to_string(),
        w,
        actors,
        ops,
        uids: HashMap::new(),
        unfed: Vec::new(),
    }
}

impl Run {
    fn ensure(&mut self, n: &str) {
        if n != "@relay" && !self.actors.contains_key(n) {
            self.actors.insert(n.to_string(), Actor::new(n));
        }
    }

    fn pubkey(&mut self, n: &str) -> DevicePublic {
        if n == "@relay" {
            self.w.relay.clone()
        } else {
            self.ensure(n);
            self.actors[n].public()
        }
    }

    fn device(&mut self, n: &str) -> DeviceId {
        self.pubkey(n).device_id()
    }

    fn member(&mut self, n: &str) -> MemberId {
        if n == "@relay" {
            ids::member_id(&self.w.team, &self.w.relay.ed25519_pub)
        } else {
            self.ensure(n);
            self.w.member_of(&self.actors[n])
        }
    }

    fn op_hash(&self, label: &str) -> [u8; 32] {
        if label == "missing" {
            return [0x77; 32];
        }
        self.ops
            .get(label)
            .unwrap_or_else(|| panic!("{}: no op labelled {label}", self.name))
            .hash()
    }

    fn grant(&mut self, v: Option<&Value>, default: &str) -> GrantRef {
        match v {
            None | Some(Value::Null) => {
                self.ensure(default);
                self.w.grant(&self.actors[default])
            }
            Some(Value::String(a)) => {
                self.ensure(a);
                self.w.grant(&self.actors[a.as_str()])
            }
            Some(o) => {
                let op = self.op_hash(str_of(o, "op"));
                GrantRef {
                    op,
                    device: self.device(str_of(o, "device")),
                }
            }
        }
    }

    fn uid_for(&mut self, by: &str, name: &str) -> Uid {
        if name == "foreign" {
            return [0x55; 16];
        }
        if let Some(u) = self.uids.get(name) {
            return *u;
        }
        self.ensure(by);
        let u = self.w.new_uid(&self.actors[by]);
        self.uids.insert(name.to_string(), u);
        u
    }

    fn hops(&mut self, by: &str, s: &str) -> String {
        s.split(',')
            .map(|t| match t.strip_prefix('#') {
                Some(n) => format!("#{}", uid_hex(&self.uid_for(by, n))),
                None => t.to_string(),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    fn head_of(&self, d: &DeviceId) -> (u64, [u8; 32]) {
        self.w
            .store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT seq, op_hash FROM sync_chain_heads WHERE device_id = ?1",
                    [d],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?)
            })
            .expect("read head")
            .map(|(s, h)| (s as u64, h.try_into().expect("32 byte hash")))
            .unwrap_or((0, [0u8; 32]))
    }

    fn hash_at(&self, d: &DeviceId, seq: u64) -> Option<[u8; 32]> {
        self.w
            .store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT op_hash FROM sync_ops WHERE device_id = ?1 AND seq = ?2",
                    rusqlite::params![d, seq as i64],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?)
            })
            .expect("read op")
            .map(|h| h.try_into().expect("32 byte hash"))
    }

    fn is_admin_device(&self, d: &DeviceId) -> bool {
        matches!(
            roster::role_of(&self.w.store, d).ok().flatten(),
            Some(Role::Owner) | Some(Role::Admin)
        )
    }

    fn cut_entry(&mut self, e: &Value) -> Cut {
        let dev_name = str_of(e, "device");
        let did = self.device(dev_name);
        let (head_seq, _) = self.head_of(&did);
        let last_seq = match e.get("last_seq") {
            Some(Value::Number(n)) => n.as_u64().expect("last_seq"),
            _ => head_seq,
        };
        let last_hash = match opt_str(e, "last_hash") {
            Some("zero") => [0u8; 32],
            Some("bad") => [0xAB; 32],
            _ => self.hash_at(&did, last_seq).unwrap_or([0u8; 32]),
        };
        let trb = self.grant(e.get("target_role_basis"), dev_name);
        let admin = self.is_admin_device(&did);
        let tb = match e.get("target_basis") {
            None => admin.then(|| trb.clone()),
            Some(Value::Null) => None,
            Some(v) => Some(self.grant(Some(v), dev_name)),
        };
        Cut {
            device: did,
            last_seq,
            last_hash,
            target_basis: tb,
            target_role_basis: trb,
            last_seen_counter: 0,
            void_recovery: e
                .get("void_recovery")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }
    }

    fn cuts(&mut self, by: &str, member: &str, f: &Value) -> Vec<Cut> {
        if let Some(list) = f.get("cuts").and_then(Value::as_array) {
            let mut out = Vec::new();
            for e in list {
                out.push(self.cut_entry(e));
            }
            return out;
        }
        let m = self.member(member);
        self.ensure(by);
        let last = f.get("last_seq").and_then(Value::as_u64);
        let mut cuts = self.w.cuts_of_member(&self.actors[by], &m, last);
        if let Some(only) = f.get("only").and_then(Value::as_array) {
            let mut keep: Vec<DeviceId> = Vec::new();
            for n in only {
                keep.push(self.device(n.as_str().expect("only: actor names")));
            }
            cuts.retain(|c| keep.contains(&c.device));
        }
        if f.get("keep_recovery").and_then(Value::as_bool) == Some(true) {
            for c in cuts.iter_mut() {
                c.void_recovery = false;
            }
        }
        cuts
    }

    fn seqs(&mut self, v: Option<&Value>) -> Vec<(String, DeviceId, u64)> {
        let mut out = Vec::new();
        for e in v.and_then(Value::as_array).expect("a list of [actor, seq]") {
            let name = e[0].as_str().expect("actor name").to_string();
            let did = self.device(&name);
            let seq = match &e[1] {
                Value::Number(n) => n.as_u64().expect("seq"),
                _ => self.head_of(&did).0,
            };
            out.push((name, did, seq));
        }
        out
    }

    #[allow(clippy::field_reassign_with_default)]
    fn host_fields(&mut self, by: &str, f: &Value) -> HostFields {
        let st = |k: &str| f.get(k).and_then(Value::as_str).map(str::to_string);
        let mut h = HostFields::default();
        h.name = st("name");
        h.address = st("address");
        if let Some(p) = f.get("port").and_then(Value::as_u64) {
            h.port = Some(Some(p as u16));
        }
        if let Some(x) = st("username") {
            h.username = Some(Some(x));
        }
        if let Some(x) = st("proxy_jump") {
            h.proxy_jump = Some(Some(self.hops(by, &x)));
        }
        if let Some(b) = f.get("forward_agent").and_then(Value::as_bool) {
            h.forward_agent = Some(Some(b));
        }
        if let Some(x) = st("remote_command") {
            h.remote_command = Some(Some(x));
        }
        if let Some(x) = st("environment") {
            h.environment = Some(Some(x));
        }
        if let Some(x) = st("transport") {
            h.transport = Some(Some(x));
        }
        if let Some(g) = f.get("group_uids").and_then(Value::as_array) {
            let mut v: Vec<Uid> = Vec::new();
            for n in g {
                v.push(self.uid_for(by, n.as_str().expect("group name")));
            }
            v.sort();
            v.dedup();
            h.group_uids = Some(v);
        }
        if let Some(b) = f.get("favorite").and_then(Value::as_bool) {
            h.favorite = Some(b);
        }
        if let Some(b) = f.get("has_password").and_then(Value::as_bool) {
            h.has_password = Some(b);
        }
        if let Some(x) = st("secret_lookup") {
            h.secret_lookup = Some(Some(x));
        }
        h
    }

    #[allow(clippy::field_reassign_with_default)]
    fn group_fields(&mut self, by: &str, f: &Value) -> GroupFields {
        let st = |k: &str| f.get(k).and_then(Value::as_str).map(str::to_string);
        let mut g = GroupFields::default();
        g.name = st("name");
        if let Some(x) = st("default_proxy_jump") {
            g.default_proxy_jump = Some(Some(self.hops(by, &x)));
        }
        if let Some(b) = f.get("default_forward_agent").and_then(Value::as_bool) {
            g.default_forward_agent = Some(Some(b));
        }
        if let Some(x) = st("default_username") {
            g.default_username = Some(Some(x));
        }
        if let Some(x) = st("default_transport") {
            g.default_transport = Some(Some(x));
        }
        if let Some(p) = st("parent") {
            g.parent_uid = Some(Some(self.uid_for(by, &p)));
        }
        g
    }

    fn rotate_body(&mut self, by: &str) -> ShareKeyRotateBody {
        ShareKeyRotateBody {
            share: self.w.domain,
            key_epoch: 1,
            key_id: [1u8; 32],
            prev_key_id: None,
            basis: self.grant(None, by),
            seen: Vec::new(),
            cause: RotateCause::Genesis,
            cuts: Vec::new(),
            recipients: Vec::new(),
            grants: Vec::new(),
            history_links: Vec::new(),
        }
    }

    fn genesis_nonce(&self) -> Option<[u8; 16]> {
        match &self.ops["genesis"].body {
            OpBody::Team(TeamOp::ShareCreate { nonce, .. }) => Some(*nonce),
            _ => None,
        }
    }

    /// The symbolic body `{"Variant": {..}}` as a real op body, fields defaulted from the signer `by`.
    fn body(&mut self, by: &str, v: &Value) -> OpBody {
        let (variant, f) = v
            .as_object()
            .and_then(|o| o.iter().next())
            .unwrap_or_else(|| panic!("{}: a body is {{\"Variant\": {{..}}}}", self.name));
        let t = |op: TeamOp| OpBody::Team(op);
        match variant.as_str() {
            "MemberAdd" => {
                let who = str_of(f, "who");
                let role = role_of_str(opt_str(f, "role").unwrap_or("writer"));
                let member = self.member(opt_str(f, "member_of").unwrap_or(who));
                let basis = self.grant(f.get("basis"), by);
                let device = self.pubkey(who);
                t(TeamOp::MemberAdd {
                    member,
                    device,
                    name: who.trim_start_matches('@').to_string(),
                    role,
                    invite: opt_str(f, "invite").map(sid),
                    spaces: ids_of(f.get("spaces")),
                    basis,
                })
            }
            "MemberDeviceAdd" => {
                let member = self.member(str_of(f, "member"));
                let dev = str_of(f, "device");
                let device = self.pubkey(dev);
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::MemberDeviceAdd {
                    member,
                    device,
                    name: dev.to_string(),
                    via_recovery: f
                        .get("via_recovery")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    basis,
                })
            }
            "MemberRemove" | "ShareMemberRemove" => {
                let who = str_of(f, "member");
                let member = self.member(who);
                let cuts = self.cuts(by, who, f);
                let basis = self.grant(f.get("basis"), by);
                if variant == "MemberRemove" {
                    t(TeamOp::MemberRemove {
                        member,
                        cuts,
                        basis,
                    })
                } else {
                    t(TeamOp::ShareMemberRemove {
                        share: self.w.domain,
                        member,
                        cuts,
                        basis,
                    })
                }
            }
            "MemberRoleSet" => {
                let who = str_of(f, "member");
                let member = self.member(who);
                let list = self.seqs(f.get("devices"));
                let first = list.first().expect("devices").0.clone();
                let trb = match f.get("target_role_basis") {
                    None => self.grant(None, &first),
                    v => self.grant(v, &first),
                };
                let admin = self.is_admin_device(&list[0].1);
                let tb = match f.get("target_basis") {
                    None => admin.then(|| trb.clone()),
                    Some(Value::Null) => None,
                    v => Some(self.grant(v, &first)),
                };
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::MemberRoleSet {
                    member,
                    role: role_of_str(str_of(f, "role")),
                    devices: list
                        .into_iter()
                        .map(|(_, device, s)| RoleBoundary {
                            device,
                            effective_after_seq: s,
                        })
                        .collect(),
                    target_basis: tb,
                    target_role_basis: trb,
                    basis,
                })
            }
            "MemberRecoveryRegister" => {
                let member = self.member(opt_str(f, "member").unwrap_or(by));
                let recovery = self.pubkey(str_of(f, "recovery"));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::MemberRecoveryRegister {
                    member,
                    recovery,
                    argon2: argon2(opt_str(f, "argon2")),
                    basis,
                })
            }
            "MemberRecoveryReplace" => {
                let member = self.member(opt_str(f, "member").unwrap_or(by));
                let recovery = opt_str(f, "recovery").map(|n| self.pubkey(n));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::MemberRecoveryReplace {
                    member,
                    argon2: recovery.as_ref().map(|_| argon2(opt_str(f, "argon2"))),
                    recovery,
                    basis,
                })
            }
            "RecoveryReject" => t(TeamOp::RecoveryReject {
                cut_hash: self.op_hash(str_of(f, "cut")),
            }),
            "OwnerTransfer" => {
                let new_owner = self.member(str_of(f, "new_owner"));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::OwnerTransfer { new_owner, basis })
            }
            "OwnerTransferPropose" => {
                let new_owner = self.member(str_of(f, "new_owner"));
                let owner_seen = self
                    .seqs(f.get("owner_seen"))
                    .into_iter()
                    .map(|(_, device, seq)| SeqSeen { device, seq })
                    .collect();
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::OwnerTransferPropose {
                    new_owner,
                    owner_seen,
                    basis,
                })
            }
            "OwnerTransferConfirm" => {
                let propose = self.op_hash(str_of(f, "propose"));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::OwnerTransferConfirm { propose, basis })
            }
            "OwnerTransferCancel" => t(TeamOp::OwnerTransferCancel {
                propose: self.op_hash(str_of(f, "propose")),
            }),
            "InviteCreate" => {
                let name = str_of(f, "invite");
                let approver = match opt_str(f, "approver") {
                    None | Some("any") => Approver::Any,
                    Some(n) => Approver::Device(self.device(n)),
                };
                let for_member = opt_str(f, "for_member").map(|n| self.member(n));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::InviteCreate {
                    invite: sid(name),
                    approver,
                    role: role_of_str(opt_str(f, "role").unwrap_or("writer")),
                    spaces: ids_of(f.get("spaces")),
                    for_member,
                    expiry: 4_102_444_800,
                    ssh_pub: [1u8; 32],
                    label: name.to_string(),
                    basis,
                })
            }
            "InviteRevoke" => t(TeamOp::InviteRevoke {
                invite: sid(str_of(f, "invite")),
            }),
            "HubKey" => {
                let relay = self.pubkey(opt_str(f, "relay").unwrap_or("hubrelay"));
                let prev = opt_str(f, "prev").map(|l| self.op_hash(l));
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::HubKey {
                    hub: HubRef {
                        address: "hub2.test:22".to_string(),
                        ssh_fp: [8u8; 32],
                        generation: f.get("gen").and_then(Value::as_u64).expect("gen"),
                        prev,
                    },
                    relay,
                    basis,
                })
            }
            "TeamCreate" => {
                let owner = self.pubkey(opt_str(f, "owner").unwrap_or(by));
                let nonce = [0x42u8; 16];
                let team = if opt_str(f, "team") == Some("domain") {
                    self.w.domain
                } else {
                    ids::team_id(&owner.ed25519_pub, &nonce)
                };
                let member = ids::member_id(&team, &owner.ed25519_pub);
                t(TeamOp::TeamCreate {
                    team,
                    nonce,
                    name: "team".to_string(),
                    preset: Preset::Small,
                    k: 1,
                    min_format: 1,
                    owner: Dev {
                        member,
                        device: owner,
                        name: by.to_string(),
                    },
                    relay: self.w.relay.clone(),
                    hub: HubRef {
                        address: "hub.test:22".to_string(),
                        ssh_fp: [7u8; 32],
                        generation: 1,
                        prev: None,
                    },
                })
            }
            "ShareCreate" => {
                let nonce: [u8; 16] = match opt_str(f, "nonce") {
                    Some(n) => blake3::hash(n.as_bytes()).as_bytes()[..16]
                        .try_into()
                        .expect("16"),
                    None => self.genesis_nonce().unwrap_or([0x24u8; 16]),
                };
                let share = match opt_str(f, "share") {
                    Some("wrong") => DomainId([0x66; 8]),
                    Some("team") => self.w.team,
                    Some("domain") => self.w.domain,
                    _ => ids::share_id(&self.w.team, &nonce),
                };
                let creator_name = opt_str(f, "creator").unwrap_or(by);
                let creator = Dev {
                    member: self.member(creator_name),
                    device: self.pubkey(creator_name),
                    name: creator_name.to_string(),
                };
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::ShareCreate {
                    share,
                    nonce,
                    name: opt_str(f, "name").unwrap_or("space").to_string(),
                    creds: if opt_str(f, "creds") == Some("sealed") {
                        CredsMode::Sealed
                    } else {
                        CredsMode::None
                    },
                    relay: self.w.relay.clone(),
                    creator,
                    basis,
                })
            }
            "ShareCredsEnable" => {
                let rotate = self.rotate_body(by);
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::ShareCredsEnable {
                    share: self.w.domain,
                    rotate,
                    basis,
                })
            }
            "ShareMemberAdd" => {
                let mut members = Vec::new();
                for e in f.get("members").and_then(Value::as_array).expect("members") {
                    let who = e[0].as_str().expect("actor");
                    // an optional third element names the member the device belongs to (default: its own)
                    let member = match e.get(2).and_then(Value::as_str) {
                        Some(of) => self.member(of),
                        None => self.member(who),
                    };
                    members.push(ShareMember {
                        member,
                        device: self.pubkey(who),
                        name: who.trim_start_matches('@').to_string(),
                        role: role_of_str(e[1].as_str().expect("role")),
                        invite: None,
                    });
                }
                let rotate = if f.get("rotate").and_then(Value::as_bool) == Some(true) {
                    Some(self.rotate_body(by))
                } else {
                    None
                };
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::ShareMemberAdd {
                    share: self.w.domain,
                    members,
                    history: HistoryMode::Full,
                    baseline: [0u8; 32],
                    rotate,
                    pending_rewrap: Vec::new(),
                    history_links: Vec::new(),
                    grants: Vec::new(),
                    basis,
                })
            }
            "SpacePolicySet" => {
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::SpacePolicySet {
                    share: self.w.domain,
                    allow: vec!["tunnels".to_string()],
                    basis,
                })
            }
            "TeamPolicySet" => {
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::TeamPolicySet {
                    min_format: f
                        .get("min_format")
                        .and_then(Value::as_u64)
                        .map(|x| x as u16),
                    admin_cosign_k: f
                        .get("admin_cosign_k")
                        .and_then(Value::as_u64)
                        .map(|x| x as u8),
                    basis,
                })
            }
            "ExposureAck" => {
                let basis = self.grant(f.get("basis"), by);
                t(TeamOp::ExposureAck {
                    removal: self.op_hash(str_of(f, "removal")),
                    cred_ids: Vec::new(),
                    reason: "rotated".to_string(),
                    basis,
                })
            }
            "HostPin" => t(TeamOp::HostPin {
                host_uid: self.uid_for(by, str_of(f, "host")),
                fp: [f.get("fp").and_then(Value::as_u64).unwrap_or(1) as u8; 32],
            }),
            "HostUpsert" => {
                let host_uid = self.uid_for(by, str_of(f, "uid"));
                let fields = self.host_fields(by, f.get("fields").unwrap_or(&Value::Null));
                OpBody::HostUpsert { host_uid, fields }
            }
            "HostDelete" => OpBody::HostDelete {
                host_uid: self.uid_for(by, str_of(f, "uid")),
            },
            "GroupUpsert" => {
                let group_uid = self.uid_for(by, str_of(f, "uid"));
                let fields = self.group_fields(by, f.get("fields").unwrap_or(&Value::Null));
                OpBody::GroupUpsert { group_uid, fields }
            }
            "GroupDelete" => OpBody::GroupDelete {
                group_uid: self.uid_for(by, str_of(f, "uid")),
            },
            "IdentityUpsert" => OpBody::IdentityUpsert {
                identity_uid: self.uid_for(by, str_of(f, "uid")),
                fields: IdentityFields {
                    name: opt_str(f.get("fields").unwrap_or(&Value::Null), "name")
                        .map(str::to_string),
                    ..Default::default()
                },
            },
            "IdentityDelete" => OpBody::IdentityDelete {
                identity_uid: self.uid_for(by, str_of(f, "uid")),
            },
            "DeviceRevoke" => OpBody::DeviceRevoke {
                device_id: self.device(str_of(f, "device")),
            },
            other => panic!("{}: unknown body {other}", self.name),
        }
    }

    fn emit(&mut self, label: Option<&str>, by: &str, body: OpBody, s: &Value) {
        self.ensure(by);
        let domain: Option<Option<[u8; 8]>> = match opt_str(s, "domain") {
            Some("other") => Some(Some([0xD0; 8])),
            Some("none") => Some(None),
            _ => None,
        };
        let lamport = s.get("lamport").and_then(Value::as_u64);
        let feed = s.get("feed").and_then(Value::as_bool).unwrap_or(true);
        let who = &self.actors[by];
        let op = match (domain, lamport) {
            (Some(d), _) => self.w.op_in_domain(who, body, d),
            (None, Some(l)) => self.w.op_with_lamport(who, body, l),
            (None, None) => self.w.op_body(who, body),
        };
        if feed {
            self.w.feed_one(&op);
        }
        if let Some(l) = label {
            if !feed {
                self.unfed.push(l.to_string());
            }
            self.ops.insert(l.to_string(), op);
        }
    }

    fn step(&mut self, s: &Value) -> Result<(), String> {
        let label = opt_str(s, "as");
        if let Some(a) = s.get("add") {
            let (by, who, role) = (
                a[0].as_str().unwrap(),
                a[1].as_str().unwrap(),
                a[2].as_str().unwrap(),
            );
            let body = if self.w.kind == DomainKind::Share {
                json!({"ShareMemberAdd": {"members": [[who, role]]}})
            } else {
                let mut f = json!({"who": who, "role": role});
                for k in ["invite", "spaces", "basis", "member_of"] {
                    if let Some(v) = s.get(k) {
                        f[k] = v.clone();
                    }
                }
                json!({"MemberAdd": f})
            };
            let b = self.body(by, &body);
            self.emit(label, by, b, s);
        } else if let Some(a) = s.get("add_device") {
            let (by, new, of) = (
                a[0].as_str().unwrap(),
                a[1].as_str().unwrap(),
                a[2].as_str().unwrap(),
            );
            let mut f = json!({"member": of, "device": new});
            if let Some(v) = s.get("basis") {
                f["basis"] = v.clone();
            }
            let b = self.body(by, &json!({"MemberDeviceAdd": f}));
            self.emit(label, by, b, s);
        } else if let Some(a) = s.get("cut") {
            let (by, target) = (a[0].as_str().unwrap(), a[1].as_str().unwrap());
            let mut f = json!({"member": target});
            for k in ["last_seq", "only", "keep_recovery", "basis"] {
                if let Some(v) = s.get(k) {
                    f[k] = v.clone();
                }
            }
            let variant = if self.w.kind == DomainKind::Share {
                "ShareMemberRemove"
            } else {
                "MemberRemove"
            };
            let b = self.body(by, &json!({ variant: f }));
            self.emit(label, by, b, s);
        } else if let Some(l) = s.get("op").and_then(Value::as_str) {
            let by = str_of(s, "by");
            let b = self.body(by, &s["body"]);
            self.emit(Some(l), by, b, s);
        } else if let Some(list) = s.get("feed").and_then(Value::as_array) {
            let ops: Vec<Op> = list
                .iter()
                .map(|l| {
                    let l = l.as_str().expect("label");
                    self.unfed.retain(|u| u != l);
                    self.ops
                        .get(l)
                        .unwrap_or_else(|| panic!("{}: no op labelled {l}", self.name))
                        .clone()
                })
                .collect();
            let chunk = s
                .get("chunk")
                .and_then(Value::as_u64)
                .map_or(ops.len().max(1), |c| c as usize);
            for part in ops.chunks(chunk.max(1)) {
                self.w.feed(part);
            }
        } else if let Some(a) = s.get("fork") {
            let name = a[0].as_str().unwrap();
            let seq = a[1].as_u64().unwrap();
            let dev = self.device(name);
            let at = self
                .w
                .all_ops()
                .into_iter()
                .find(|o| o.device_id == dev && o.seq == seq)
                .unwrap_or_else(|| panic!("{}: {name} has no op at seq {seq}", self.name));
            self.w.add_fork(&dev, seq, &at, &at);
            self.w.settle_now();
        } else if let Some(l) = s.get("approve").and_then(Value::as_str) {
            let op = self.ops[l].clone();
            self.w.decide(&op, true);
            self.w.settle_now();
        } else if let Some(l) = s.get("reject").and_then(Value::as_str) {
            let op = self.ops[l].clone();
            self.w.decide(&op, false);
            self.w.settle_now();
        } else if s.get("settle").is_some() {
            self.w.settle_now();
        } else if let Some(rd) = s.get("roster_devices") {
            // the roster's active devices as the engine writes them into the share (Q8 input)
            let mut rows = Vec::new();
            for (dev, v) in rd.as_object().expect("roster_devices object") {
                let (member, role) = (v[0].as_str().unwrap(), v[1].as_str().unwrap());
                self.ensure(dev);
                let d = self.device(dev);
                let mem = self.member(member);
                rows.push((d, mem.hex(), role.to_string()));
            }
            self.w.set_meta(
                "share_roster_devices",
                serde_json::to_string(&rows).unwrap().as_bytes(),
            );
            self.w.settle_now();
        } else if let Some(c) = s.get("check") {
            return self.check_on(&self.w, c);
        } else {
            panic!("{}: unknown step {s}", self.name);
        }
        Ok(())
    }

    fn actor_device(&self, n: &str) -> DeviceId {
        self.actors
            .get(n)
            .unwrap_or_else(|| panic!("{}: no actor {n}", self.name))
            .device()
    }

    fn fail<T>(&self, msg: String) -> Result<T, String> {
        Err(format!("{}: {msg}", self.name))
    }

    /// Every check key of `c` against the world `w` (the row's own, or a replay of its ops in another order).
    fn check_on(&self, w: &W, c: &Value) -> Result<(), String> {
        for e in c
            .get("expect")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let label = str_of(e, "label");
            let Some(op) = self.ops.get(label) else {
                return self.fail(format!("no op labelled {label}"));
            };
            let (st, rs) = w.state(op);
            let want = str_of(e, "state");
            let want_reason = opt_str(e, "reason");
            let ok = match want {
                "applied" => matches!(st.as_str(), "applied" | "approved") && rs.is_none(),
                "void" => {
                    st == "void"
                        && match want_reason {
                            Some("*") => rs.is_some(),
                            Some(r) => rs.as_deref() == Some(format!("team-void:{r}").as_str()),
                            None => rs.is_some(),
                        }
                }
                "pending" => st == "pending" && rs.as_deref() == want_reason,
                other => return self.fail(format!("unknown state {other}")),
            };
            if !ok {
                return self.fail(format!(
                    "op {label} is ({st}, {rs:?}), expected {want} {want_reason:?}"
                ));
            }
        }
        for g in c
            .get("counts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let mut applied = 0u64;
            let mut void: BTreeMap<String, u64> = BTreeMap::new();
            let mut pending: BTreeMap<String, u64> = BTreeMap::new();
            for l in g["labels"].as_array().expect("labels") {
                let op = &self.ops[l.as_str().expect("label")];
                match w.state(op) {
                    (s, None) if s == "applied" || s == "approved" => applied += 1,
                    (s, Some(r)) if s == "void" => {
                        *void
                            .entry(r.trim_start_matches("team-void:").to_string())
                            .or_default() += 1
                    }
                    (s, Some(r)) if s == "pending" => *pending.entry(r).or_default() += 1,
                    other => return self.fail(format!("count: unexpected {other:?}")),
                }
            }
            let tally = |k: &str| -> BTreeMap<String, u64> {
                g.get(k)
                    .and_then(Value::as_object)
                    .map(|o| {
                        o.iter()
                            .map(|(a, b)| (a.clone(), b.as_u64().unwrap()))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if applied != g.get("applied").and_then(Value::as_u64).unwrap_or(0)
                || void != tally("void")
                || pending != tally("pending")
            {
                return self.fail(format!(
                    "counts: applied {applied}, void {void:?}, pending {pending:?}, expected {g}"
                ));
            }
        }
        if let Some(g) = c.get("winner_is_lowest_hash") {
            let labels: Vec<&str> = g["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap())
                .collect();
            let winner = labels
                .iter()
                .min_by_key(|l| self.ops[**l].hash())
                .copied()
                .unwrap();
            for l in &labels {
                let st = w.state(&self.ops[*l]);
                let want_ok = if *l == winner {
                    w.applied(&self.ops[*l])
                } else {
                    st.0 == "void"
                        && st.1.as_deref()
                            == Some(format!("team-void:{}", str_of(g, "loser")).as_str())
                };
                if !want_ok {
                    return self.fail(format!("lowest hash {winner} should win; {l} is {st:?}"));
                }
            }
        }
        for (n, want) in c
            .get("roster")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let dev = self.actor_device(n);
            let rows = roster::members(&w.store).map_err(|e| e.to_string())?;
            let got = rows
                .iter()
                .find(|r| r.device == dev)
                .map(|r| match r.state {
                    MemberState::Active => "active",
                    MemberState::Cut => "cut",
                    MemberState::Held => "held",
                })
                .unwrap_or("absent");
            if Some(got) != want.as_str() {
                return self.fail(format!("roster {n} is {got}, expected {want}"));
            }
        }
        for (n, want) in c
            .get("roles")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let dev = self.actor_device(n);
            let got = roster::role_of(&w.store, &dev)
                .map_err(|e| e.to_string())?
                .map_or("none", |r| r.as_str());
            if Some(got) != want.as_str() {
                return self.fail(format!("role of {n} is {got}, expected {want}"));
            }
        }
        for (n, want) in c
            .get("chains")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let got = w.chain_len(&self.actors[n.as_str()]) as u64;
            if Some(got) != want.as_u64() {
                return self.fail(format!("chain_len of {n} is {got}, expected {want}"));
            }
        }
        if let Some(n) = c.get("held").and_then(Value::as_u64) {
            let got = roster::held(&w.store).map_err(|e| e.to_string())?.len() as u64;
            if got != n {
                return self.fail(format!("team_held has {got} rows, expected {n}"));
            }
        }
        if let Some(n) = c.get("hub_generation").and_then(Value::as_u64) {
            let got = roster::hub(&w.store).map_err(|e| e.to_string())?.generation;
            if got != n {
                return self.fail(format!("hub generation {got}, expected {n}"));
            }
        }
        for (n, want) in c
            .get("invites")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let row = roster::invite(&w.store, &sid(n)).map_err(|e| e.to_string())?;
            let got = row.map_or("none".to_string(), |r| r.state);
            if Some(got.as_str()) != want.as_str() {
                return self.fail(format!("invite {n} is {got}, expected {want}"));
            }
        }
        if let Some(n) = c.get("spaces").and_then(Value::as_u64) {
            let got = roster::spaces(&w.store).map_err(|e| e.to_string())?.len() as u64;
            if got != n {
                return self.fail(format!("{got} spaces, expected {n}"));
            }
        }
        if let Some(n) = opt_str(c, "policy_owner") {
            let got = roster::policy(&w.store).map_err(|e| e.to_string())?.owner;
            let want = w.member_of(&self.actors[n]);
            if got != want {
                return self.fail(format!(
                    "policy owner is {}, expected {n} ({})",
                    got.hex(),
                    want.hex()
                ));
            }
        }
        Ok(())
    }

    fn permute(&self, row: &Value) -> Result<(), String> {
        let all = self.w.all_ops();
        if !self.unfed.is_empty() || all.len() > 5 {
            return self.fail(format!(
                "permute needs every op fed and at most 5 ops, has {}",
                all.len()
            ));
        }
        fn go(cur: &mut Vec<usize>, rest: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
            if rest.is_empty() {
                out.push(cur.clone());
                return;
            }
            for i in 0..rest.len() {
                let x = rest.remove(i);
                cur.push(x);
                go(cur, rest, out);
                cur.pop();
                rest.insert(i, x);
            }
        }
        let mut perms = Vec::new();
        go(&mut Vec::new(), &mut (0..all.len()).collect(), &mut perms);
        for p in perms {
            let order: Vec<Op> = p.iter().map(|&i| all[i].clone()).collect();
            let w2 = self.w.replay(&order, 1);
            if let Err(e) = self.check_on(&w2, row) {
                return Err(format!("{e} (order {p:?})"));
            }
        }
        Ok(())
    }
}

fn run_row(row: &Value) -> Result<(), String> {
    let name = str_of(row, "name").to_string();
    let mut r = start(&name, &row["setup"]);
    for s in row["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("{name}: steps"))
    {
        r.step(s)?;
    }
    r.check_on(&r.w, row)?;
    if row.get("permute").is_some() {
        r.permute(row)?;
    }
    Ok(())
}

fn rows() -> Vec<Value> {
    serde_json::from_str::<Value>(MATRIX)
        .expect("authority-matrix.json parses")
        .as_array()
        .expect("the matrix is an array")
        .clone()
}

pub(crate) fn run_named(name: &str) {
    let rows = rows();
    let row = rows
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no matrix row {name}"));
    if let Err(e) = run_row(row) {
        panic!("{e}");
    }
}

#[test]
fn matrix_has_at_least_sixty_unique_rows() {
    let rows = rows();
    assert!(rows.len() >= 60, "only {} rows", rows.len());
    let mut names: Vec<&str> = rows.iter().map(|r| str_of(r, "name")).collect();
    names.sort();
    let n = names.len();
    names.dedup();
    assert_eq!(names.len(), n, "row names are unique");
    for r in &rows {
        let has_expectation = [
            "expect",
            "counts",
            "roster",
            "roles",
            "winner_is_lowest_hash",
            "chains",
        ]
        .iter()
        .any(|k| r.get(*k).is_some());
        assert!(has_expectation, "row {} asserts nothing", str_of(r, "name"));
    }
}

/// Every row, every failure reported at once.
#[test]
fn matrix_all_rows() {
    let mut failures = Vec::new();
    for row in rows() {
        let name = str_of(&row, "name").to_string();
        match catch_unwind(AssertUnwindSafe(|| run_row(&row))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failures.push(e),
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                failures.push(format!("{name}: panicked: {msg}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} matrix rows failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// The rows the mutation checklist (plan 2.8) names, each as its own test.

#[test]
fn one_admin_cuts_non_admin() {
    run_named("one_admin_cuts_non_admin");
}

#[test]
fn junior_cannot_cut_senior() {
    run_named("junior_cannot_cut_senior");
}

#[test]
fn promote_while_cut_stays_cut() {
    run_named("promote_while_cut_stays_cut");
}

#[test]
fn relay_as_recipient_is_void() {
    run_named("relay_as_recipient_is_void");
    run_named("relay_as_member_is_void");
}

#[test]
fn company_three_admins_single_sig_admin_add_is_void_in_every_order() {
    run_named("company_three_admins_single_sig_admin_add_is_void_in_every_order");
}

/// The device cap (256) is judged at the add: with the owner and 256 writers one add is over, whatever the
/// arrival order (which one is decided by the op hash, never by time). The 200 recipient cap of a rotation is
/// not testable in Stage 1: every `rotate` is void `creds-later` (matrix row `sharememberadd_with_rotate`).
#[test]
fn cap_256_devices_enforced_at_add() {
    let (mut w, owner) = W::roster(Preset::Small);
    let basis = w.grant(&owner);
    let mut ops = Vec::new();
    for i in 0..256 {
        let who = w.actor(&format!("w{i}"));
        ops.push(w.op(
            &owner,
            TeamOp::MemberAdd {
                member: ids::member_id(&w.team, &who.public().ed25519_pub),
                device: who.public(),
                name: who.name.clone(),
                role: Role::Writer,
                invite: None,
                spaces: Vec::new(),
                basis: basis.clone(),
            },
        ));
    }
    w.feed(&ops);
    let applied = ops.iter().filter(|o| w.applied(o)).count();
    let over: Vec<_> = ops.iter().filter_map(|o| w.void_code(o)).collect();
    assert_eq!(applied, 255);
    assert_eq!(over, vec!["cap-devices".to_string()]);
}

/// A share log whose creator is not yet bound (`sync_meta share_creator` unset, `open_share` not run) has no
/// root: the genesis is void `genesis-not-creator`, and settles to applied once the creator is bound.
#[test]
fn genesis_without_a_bound_creator_is_void_until_bound() {
    let (roster, owner) = W::roster(Preset::Small);
    let mut w = W::share_of(&roster, &owner);
    let genesis = w.all_ops().pop().expect("genesis");
    assert!(w.applied(&genesis));
    w.store
        .with_conn(|c| {
            c.execute("DELETE FROM sync_meta WHERE key = 'share_creator'", [])?;
            Ok(())
        })
        .unwrap();
    w.settle_now();
    assert_eq!(
        w.void_code(&genesis).as_deref(),
        Some("genesis-not-creator")
    );
    w.store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO sync_meta (key, value) VALUES ('share_creator', ?1)",
                rusqlite::params![owner.device().as_bytes()],
            )?;
            Ok(())
        })
        .unwrap();
    w.settle_now();
    assert!(w.applied(&genesis));
}
