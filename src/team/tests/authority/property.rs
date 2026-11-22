//! Property tests of the authority function (plan 2.3 A2, 3.3): the state of every op and the projection are a
//! function of the SET of ops, whatever the ingest order, the chunking, the clock or the arrival times; the
//! incremental content-only path gives the answer of the full settle; a settle is idempotent and never touches a
//! local table. The logs are built with the harness; a log is a world whose `all_ops()` are the ops.

use std::collections::BTreeMap;

use rand_chacha::ChaCha8Rng;
use rand_core::{RngCore, SeedableRng};
use rusqlite::params;
use sshub_sync_proto::limits::ARGON2_MASTER_PROFILE;
use sshub_sync_proto::oplog::{GroupFields, HostFields, IdentityFields, Op, OpBody};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::{uid_hex, Uid};

use super::harness::{apply_transitions, insert_pending, Actor, W};
use crate::team::{authority, review, roster};

type States = BTreeMap<[u8; 32], (String, Option<String>)>;

fn states(w: &W) -> States {
    w.store
        .with_conn(|c| {
            let mut s = c.prepare("SELECT op_hash, state, reason FROM sync_ops")?;
            let rows = s.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            let mut m = BTreeMap::new();
            for row in rows {
                let (h, st, reason) = row?;
                let h: [u8; 32] = h.try_into().expect("32 byte hash");
                m.insert(h, (st, reason));
            }
            Ok(m)
        })
        .expect("read states")
}

fn count(w: &W, state: &str) -> usize {
    states(w).values().filter(|(s, _)| s == state).count()
}

/// The first op whose state differs, for a readable failure.
fn diff(a: &States, b: &States) -> Option<String> {
    for (h, sa) in a {
        match b.get(h) {
            Some(sb) if sb == sa => {}
            other => {
                return Some(format!(
                    "op {} is {:?} on one side and {:?} on the other",
                    hex::encode(&h[..4]),
                    sa,
                    other
                ))
            }
        }
    }
    (a.len() != b.len()).then(|| format!("{} ops against {}", a.len(), b.len()))
}

/// Creation order: the harness gives every op a lamport above all earlier ones.
fn creation_order(w: &W) -> Vec<Op> {
    let mut ops = w.all_ops();
    ops.sort_by_key(|o| (o.lamport, o.device_id.clone(), o.seq));
    ops
}

fn genesis_of(w: &W) -> Op {
    w.all_ops()
        .into_iter()
        .find(|o| matches!(o.body, OpBody::Team(TeamOp::TeamCreate { .. })))
        .expect("a roster has its TeamCreate")
}

// ---- builders ------------------------------------------------------------------------------------------

pub(crate) fn host(
    w: &mut W,
    who: &Actor,
    name: &str,
    f: impl FnOnce(&mut HostFields),
) -> (Op, Uid) {
    let uid = w.new_uid(who);
    let mut fields = HostFields {
        name: Some(name.to_string()),
        address: Some(format!("{name}.example")),
        ..Default::default()
    };
    f(&mut fields);
    let op = w.op_body(
        who,
        OpBody::HostUpsert {
            host_uid: uid,
            fields,
        },
    );
    w.feed_one(&op);
    (op, uid)
}

pub(crate) fn host_edit(w: &mut W, who: &Actor, uid: Uid, fields: HostFields) -> Op {
    let op = w.op_body(
        who,
        OpBody::HostUpsert {
            host_uid: uid,
            fields,
        },
    );
    w.feed_one(&op);
    op
}

pub(crate) fn group(
    w: &mut W,
    who: &Actor,
    name: &str,
    f: impl FnOnce(&mut GroupFields),
) -> (Op, Uid) {
    let uid = w.new_uid(who);
    let mut fields = GroupFields {
        name: Some(name.to_string()),
        ..Default::default()
    };
    f(&mut fields);
    let op = w.op_body(
        who,
        OpBody::GroupUpsert {
            group_uid: uid,
            fields,
        },
    );
    w.feed_one(&op);
    (op, uid)
}

fn group_edit(w: &mut W, who: &Actor, uid: Uid, fields: GroupFields) -> Op {
    let op = w.op_body(
        who,
        OpBody::GroupUpsert {
            group_uid: uid,
            fields,
        },
    );
    w.feed_one(&op);
    op
}

/// A small team and a share of it created by the team owner.
pub(crate) fn share_world() -> (W, Actor) {
    let (roster, owner) = W::roster(Preset::Small);
    let share = W::share_of(&roster, &owner);
    (share, owner)
}

fn argon2_ok() -> Argon2Profile {
    Argon2Profile {
        m_kib: ARGON2_MASTER_PROFILE.mem_kib,
        t: ARGON2_MASTER_PROFILE.iters,
        p: 1,
    }
}

/// owner, two admins, three writers (one with a second device), a reader; an invite used once; a Hub move; a
/// reader and a writer trying authority ops (stored void).
fn basic_roster() -> W {
    let (mut w, owner) = W::roster(Preset::Small);
    let (a1, a2) = (w.actor("a1"), w.actor("a2"));
    let (w1, w2, w3, w1b, r1) = (
        w.actor("w1"),
        w.actor("w2"),
        w.actor("w3"),
        w.actor("w1b"),
        w.actor("r1"),
    );
    let (e1, h2) = (w.actor("e1"), w.actor("hub2"));
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&owner, &a2, Role::Admin);
    w.add_member(&a1, &w1, Role::Writer);
    w.add_member(&a2, &w2, Role::Writer);
    w.add_member(&owner, &w3, Role::Writer);
    w.add_member(&a1, &r1, Role::Reader);
    w.add_device(&w1, &w1b, &w1);
    let invite = DomainId([0x11; 8]);
    let inv = w.op(
        &owner,
        TeamOp::InviteCreate {
            invite,
            approver: Approver::Any,
            role: Role::Writer,
            spaces: Vec::new(),
            for_member: None,
            expiry: 4_102_444_800,
            ssh_pub: [1u8; 32],
            label: "friend".to_string(),
            basis: w.grant(&owner),
        },
    );
    w.feed_one(&inv);
    let member = ids::member_id(&w.team, &e1.public().ed25519_pub);
    let basis = w.grant(&a2);
    let by_invite = w.op(
        &a2,
        TeamOp::MemberAdd {
            member,
            device: e1.public(),
            name: e1.name.clone(),
            role: Role::Writer,
            invite: Some(invite),
            spaces: Vec::new(),
            basis,
        },
    );
    w.feed_one(&by_invite);
    let genesis = genesis_of(&w);
    let basis = w.grant(&owner);
    let hub = w.op(
        &owner,
        TeamOp::HubKey {
            hub: HubRef {
                address: "hub2.test:22".to_string(),
                ssh_fp: [8u8; 32],
                generation: 2,
                prev: Some(genesis.hash()),
            },
            relay: h2.public(),
            basis,
        },
    );
    w.feed_one(&hub);
    // stored void: a reader and a writer try to add members
    for (who, name) in [(&r1, "x1"), (&w3, "x2")] {
        let x = w.actor(name);
        let member = ids::member_id(&w.team, &x.public().ed25519_pub);
        let basis = w.grant(who);
        let op = w.op(
            who,
            TeamOp::MemberAdd {
                member,
                device: x.public(),
                name: name.to_string(),
                role: Role::Writer,
                invite: None,
                spaces: Vec::new(),
                basis,
            },
        );
        w.feed_one(&op);
    }
    w
}

/// The same people in a share: content from the writers, a reader's op, a foreign uid, a dangerous host.
fn basic_share() -> W {
    let (mut w, owner) = share_world();
    let (a1, w1, w2, w3, r1) = (
        w.actor("a1"),
        w.actor("w1"),
        w.actor("w2"),
        w.actor("w3"),
        w.actor("r1"),
    );
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&a1, &w1, Role::Writer);
    w.add_member(&a1, &w2, Role::Writer);
    w.add_member(&owner, &w3, Role::Writer);
    w.add_member(&a1, &r1, Role::Reader);
    let (_g, gu) = group(&mut w, &w1, "prod", |_| {});
    let (_h1, u1) = host(&mut w, &w1, "web", |f| f.group_uids = Some(vec![gu]));
    host(&mut w, &w2, "db", |_| {});
    host(&mut w, &r1, "reader-host", |_| {});
    host(&mut w, &w3, "danger", |f| {
        f.forward_agent = Some(Some(true))
    });
    host_edit(
        &mut w,
        &w2,
        u1,
        HostFields {
            notes: Some(Some("edited".to_string())),
            ..Default::default()
        },
    );
    let op = w.op_body(
        &w3,
        OpBody::HostUpsert {
            host_uid: [0x55; 16],
            fields: HostFields {
                name: Some("forged".to_string()),
                address: Some("f.example".to_string()),
                ..Default::default()
            },
        },
    );
    w.feed_one(&op);
    w
}

/// An admin adds members (an admin, a writer with a second device, a writer added by the new admin), then the
/// owner cuts the admin below all of it: the whole subtree is void.
fn cut_cascade_roster() -> W {
    let (mut w, owner) = W::roster(Preset::Small);
    let (a1, b, c, d, b2) = (
        w.actor("a1"),
        w.actor("b"),
        w.actor("c"),
        w.actor("d"),
        w.actor("b2"),
    );
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&a1, &b, Role::Writer);
    w.add_member(&a1, &c, Role::Admin);
    w.add_device(&b, &b2, &b);
    w.add_member(&c, &d, Role::Writer);
    let cut = w.cut_member_at(&owner, &a1, Some(0));
    w.feed_one(&cut);
    let member = w.member_of(&d);
    let basis = w.grant(&d);
    let late = w.op(
        &d,
        TeamOp::MemberDeviceAdd {
            member,
            device: w.actor("d2").public(),
            name: "d2".to_string(),
            via_recovery: false,
            basis,
        },
    );
    w.feed_one(&late);
    w
}

/// The same cascade in a share, with content of the members the cut admin admitted.
fn cut_cascade_share() -> W {
    let (mut w, owner) = share_world();
    let (a1, wr, w2) = (w.actor("a1"), w.actor("w"), w.actor("w2"));
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&a1, &wr, Role::Writer);
    w.add_member(&owner, &w2, Role::Writer);
    host(&mut w, &wr, "cascade-a", |_| {});
    host(&mut w, &wr, "cascade-b", |_| {});
    host(&mut w, &w2, "kept", |_| {});
    let cut = w.cut_member_at(&owner, &a1, Some(0));
    w.feed_one(&cut);
    w
}

/// A member with a recovery device: registration, a thief's cut by the recovery device, the live device's
/// `RecoveryReject`, its later op, a device added through the recovery and cut by its sibling.
fn recovery_roster() -> W {
    let (mut w, owner) = W::roster(Preset::Small);
    let (al1, rec, al3, bob) = (
        w.actor("al1"),
        w.actor("rec"),
        w.actor("al3"),
        w.actor("bob"),
    );
    w.add_member(&owner, &al1, Role::Writer);
    w.add_member(&owner, &bob, Role::Writer);
    let member = w.member_of(&al1);
    let al1_grant = w.grant(&al1);
    let reg = w.op(
        &al1,
        TeamOp::MemberRecoveryRegister {
            member,
            recovery: rec.public(),
            argon2: argon2_ok(),
            basis: al1_grant.clone(),
        },
    );
    w.feed_one(&reg);
    let rec_grant = GrantRef {
        op: reg.hash(),
        device: rec.device(),
    };
    let cut = roster::build_cut(&w.store, &rec.id, &al1.device(), false).expect("cut of al1");
    let cut_r = w.op(
        &rec,
        TeamOp::MemberRemove {
            member,
            cuts: vec![cut],
            basis: rec_grant.clone(),
        },
    );
    w.feed_one(&cut_r);
    let rej = w.op(
        &al1,
        TeamOp::RecoveryReject {
            cut_hash: cut_r.hash(),
        },
    );
    w.feed_one(&rej);
    let after = w.op(
        &al1,
        TeamOp::MemberDeviceAdd {
            member,
            device: al3.public(),
            name: "al3".to_string(),
            via_recovery: false,
            basis: al1_grant.clone(),
        },
    );
    w.feed_one(&after);
    // a second recovery registration of the same member by a device that is not senior is void
    let late = w.op(
        &al3,
        TeamOp::MemberRecoveryRegister {
            member,
            recovery: w.actor("rec2").public(),
            argon2: argon2_ok(),
            basis: w.grant(&al3),
        },
    );
    w.feed_one(&late);
    // a thief cut by the recovery device whose head does not match is void
    let bad = Cut {
        last_hash: [0xAB; 32],
        ..roster::build_cut(&w.store, &rec.id, &al3.device(), false).expect("cut of al3")
    };
    let bad_cut = w.op(
        &rec,
        TeamOp::MemberRemove {
            member,
            cuts: vec![bad],
            basis: rec_grant,
        },
    );
    w.feed_one(&bad_cut);
    w
}

fn content_group_defaults() -> W {
    let (mut w, owner) = share_world();
    let w1 = w.actor("w1");
    w.add_member(&owner, &w1, Role::Writer);
    let (_g, gu) = group(&mut w, &w1, "prod", |_| {});
    for n in ["a", "b", "c"] {
        host(&mut w, &w1, n, |f| f.group_uids = Some(vec![gu]));
    }
    group_edit(
        &mut w,
        &w1,
        gu,
        GroupFields {
            default_forward_agent: Some(Some(true)),
            default_proxy_jump: Some(Some("jump.example".to_string())),
            ..Default::default()
        },
    );
    host(&mut w, &w1, "d", |f| f.group_uids = Some(vec![gu]));
    group_edit(
        &mut w,
        &w1,
        gu,
        GroupFields {
            default_username: Some(Some("ops".to_string())),
            ..Default::default()
        },
    );
    w
}

fn content_hops() -> W {
    let (mut w, owner) = share_world();
    let (w1, w2) = (w.actor("w1"), w.actor("w2"));
    w.add_member(&owner, &w1, Role::Writer);
    w.add_member(&owner, &w2, Role::Writer);
    let (_x, xu) = host(&mut w, &w1, "jump", |_| {});
    let hop = format!("#{}", uid_hex(&xu));
    host(&mut w, &w1, "inner-a", |f| {
        f.proxy_jump = Some(Some(hop.clone()))
    });
    host(&mut w, &w2, "inner-b", |f| {
        f.proxy_jump = Some(Some(hop.clone()))
    });
    let (_p, pu) = host(&mut w, &w2, "plain", |_| {});
    host_edit(
        &mut w,
        &w2,
        pu,
        HostFields {
            notes: Some(Some("n".to_string())),
            ..Default::default()
        },
    );
    host_edit(
        &mut w,
        &w1,
        xu,
        HostFields {
            address: Some("jump2.example".to_string()),
            ..Default::default()
        },
    );
    w
}

fn content_pins() -> W {
    let (mut w, owner) = share_world();
    let w1 = w.actor("w1");
    w.add_member(&owner, &w1, Role::Writer);
    let (_h1, u1) = host(&mut w, &w1, "pinned", |_| {});
    for fp in [1u8, 1, 2] {
        let pin = w.op(
            &w1,
            TeamOp::HostPin {
                host_uid: u1,
                fp: [fp; 32],
            },
        );
        w.feed_one(&pin);
    }
    // a pin that arrives BEFORE the host it names (the uid derives from the host op's own seq)
    let (seq, _) = w.next_of(&w1);
    let future = ids::creator_uid(&w1.device(), seq + 1).expect("device id");
    let early = w.op(
        &w1,
        TeamOp::HostPin {
            host_uid: future,
            fp: [9u8; 32],
        },
    );
    w.feed_one(&early);
    let late_host = w.op_body(
        &w1,
        OpBody::HostUpsert {
            host_uid: future,
            fields: HostFields {
                name: Some("later".to_string()),
                address: Some("later.example".to_string()),
                ..Default::default()
            },
        },
    );
    w.feed_one(&late_host);
    w
}

fn content_name_collision() -> W {
    let (mut w, owner) = share_world();
    let (w1, w2) = (w.actor("w1"), w.actor("w2"));
    w.add_member(&owner, &w1, Role::Writer);
    w.add_member(&owner, &w2, Role::Writer);
    let (_a, ua) = host(&mut w, &w1, "web", |_| {});
    host(&mut w, &w2, "web", |_| {});
    host(&mut w, &w2, "unique", |_| {});
    host_edit(
        &mut w,
        &w1,
        ua,
        HostFields {
            name: Some("web1".to_string()),
            ..Default::default()
        },
    );
    host(&mut w, &w2, "web1", |_| {});
    w
}

fn content_mixed() -> W {
    let (mut w, owner) = share_world();
    let (w1, w2, r1, a1) = (w.actor("w1"), w.actor("w2"), w.actor("r1"), w.actor("a1"));
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&a1, &w1, Role::Writer);
    w.add_member(&a1, &w2, Role::Writer);
    w.add_member(&a1, &r1, Role::Reader);
    let (_g, gu) = group(&mut w, &a1, "team", |_| {});
    let (_h1, u1) = host(&mut w, &w1, "one", |f| f.group_uids = Some(vec![gu]));
    let (_h2, u2) = host(&mut w, &w2, "two", |_| {});
    host(&mut w, &r1, "reader", |_| {});
    host(&mut w, &w1, "agent", |f| f.forward_agent = Some(Some(true)));
    host_edit(
        &mut w,
        &w2,
        u1,
        HostFields {
            port: Some(Some(2222)),
            ..Default::default()
        },
    );
    let del = w.op_body(&w1, OpBody::HostDelete { host_uid: u2 });
    w.feed_one(&del);
    let iu = w.new_uid(&w2);
    let ident = w.op_body(
        &w2,
        OpBody::IdentityUpsert {
            identity_uid: iu,
            fields: IdentityFields {
                name: Some("deploy".to_string()),
                ..Default::default()
            },
        },
    );
    w.feed_one(&ident);
    let cut = w.cut_member_at(&a1, &w2, Some(1));
    w.feed_one(&cut);
    host(&mut w, &w2, "after-cut", |_| {});
    w
}

/// Every log of the property tests.
fn all_logs() -> Vec<(&'static str, W)> {
    vec![
        ("basic-roster", basic_roster()),
        ("basic-share", basic_share()),
        ("cut-cascade-roster", cut_cascade_roster()),
        ("cut-cascade-share", cut_cascade_share()),
        ("recovery", recovery_roster()),
        ("content-group-defaults", content_group_defaults()),
        ("content-hops", content_hops()),
        ("content-pins", content_pins()),
        ("content-name-collision", content_name_collision()),
        ("content-mixed", content_mixed()),
    ]
}

// ---- tests ---------------------------------------------------------------------------------------------

#[test]
fn logs_are_not_trivial() {
    for (name, w) in all_logs() {
        let n = w.all_ops().len();
        assert!(n >= 8, "{name}: only {n} ops");
    }
    let basic = basic_roster();
    assert!(
        count(&basic, "void") >= 2,
        "the reader's and the writer's authority ops are stored void"
    );
    let cascade = cut_cascade_roster();
    assert!(
        count(&cascade, "void") >= 4,
        "the cut admin's subtree is void"
    );
    let share = basic_share();
    assert!(
        count(&share, "pending") >= 1,
        "the dangerous host waits for review"
    );
    assert!(
        count(&share, "void") >= 2,
        "the reader's host and the forged uid are void"
    );
    let rec = recovery_roster();
    assert!(
        count(&rec, "void") >= 2,
        "the rejected cut and the bad recovery ops are void"
    );
}

#[test]
fn settle_independent_of_ingest_order() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x7EA41);
    let logs = [
        ("basic-roster", basic_roster()),
        ("basic-share", basic_share()),
        ("cut-cascade-roster", cut_cascade_roster()),
        ("cut-cascade-share", cut_cascade_share()),
        ("recovery", recovery_roster()),
    ];
    for (name, base) in logs {
        let canonical_ops = base.all_ops();
        let canonical = base.replay(&canonical_ops, canonical_ops.len());
        let (want_hash, want_states) = (canonical.hash(), states(&canonical));
        // the world built op by op agrees with the one settled in one go
        assert_eq!(
            base.hash(),
            want_hash,
            "{name}: built incrementally vs settled at once"
        );
        assert_eq!(
            diff(&states(&base), &want_states),
            None,
            "{name}: built incrementally vs settled at once"
        );
        for round in 0..200 {
            let mut order = canonical_ops.clone();
            for i in (1..order.len()).rev() {
                let j = (rng.next_u64() % (i as u64 + 1)) as usize;
                order.swap(i, j);
            }
            let chunk = 1 + (rng.next_u32() % 5) as usize;
            let w = base.replay(&order, chunk);
            assert_eq!(
                w.hash(),
                want_hash,
                "{name}: projection hash differs in order {round} (chunks of {chunk})"
            );
            assert_eq!(
                diff(&states(&w), &want_states),
                None,
                "{name}: states differ in order {round} (chunks of {chunk})"
            );
        }
    }
}

/// The incremental path (`can_settle_incrementally` then `settle_incremental`, else `settle`) over `ops` in
/// chunks; returns the world and how many chunks took the incremental path.
fn run_chunks(base: &W, ops: &[Op], chunk: usize) -> (W, usize) {
    let inc = base.replay(&[], 1);
    let (kind, domain) = (inc.kind, inc.domain);
    let mut incremental = 0;
    for part in ops.chunks(chunk) {
        inc.store
            .with_conn(|c| {
                let mut hashes = Vec::new();
                for op in part {
                    hashes.push(insert_pending(c, op)?);
                }
                let ts = if authority::can_settle_incrementally(c, &hashes)? {
                    incremental += 1;
                    authority::settle_incremental(c, kind, domain, &hashes)?
                } else {
                    authority::settle(c, kind, domain)?
                };
                apply_transitions(c, &ts)
            })
            .expect("chunk");
    }
    (inc, incremental)
}

#[test]
fn incremental_equals_full() {
    let mut failures = Vec::new();
    let mut used_incremental = 0;
    for (name, base) in all_logs() {
        let ops = creation_order(&base);
        let full = base.replay(&ops, ops.len());
        let (want_hash, want_states) = (full.hash(), states(&full));
        for chunk in [1usize, 7, 500] {
            let (inc, n) = run_chunks(&base, &ops, chunk);
            used_incremental += n;
            if let Some(d) = diff(&states(&inc), &want_states) {
                failures.push(format!("{name}, chunks of {chunk}: {d}"));
            } else if inc.hash() != want_hash {
                failures.push(format!(
                    "{name}, chunks of {chunk}: projection hash differs"
                ));
            }
        }
    }
    assert!(
        used_incremental > 0,
        "no chunk of any log took the incremental path"
    );
    assert!(
        failures.is_empty(),
        "incremental differs from full:\n{}",
        failures.join("\n")
    );
}

/// Design 5.2 and plan 3.3: a later group default is a full settle; as `review::tier_of` is coded it holds the
/// DEFAULT op itself (tier B, pending `tier`) and leaves the earlier hosts applied (the per-host effective tuple
/// of design 5.2 is not computed there).
#[test]
fn later_group_default_holds_earlier_hosts() {
    let (mut w, owner) = share_world();
    let w1 = w.actor("w1");
    w.add_member(&owner, &w1, Role::Writer);
    let (_g, gu) = group(&mut w, &w1, "prod", |_| {});
    let hosts: Vec<Op> = ["a", "b", "c"]
        .iter()
        .map(|n| host(&mut w, &w1, n, |f| f.group_uids = Some(vec![gu])).0)
        .collect();
    for h in &hosts {
        assert_eq!(
            w.state(h),
            ("applied".to_string(), None),
            "hosts without a default apply at once"
        );
    }
    let default = group_edit(
        &mut w,
        &w1,
        gu,
        GroupFields {
            default_forward_agent: Some(Some(true)),
            default_proxy_jump: Some(Some("jump.example".to_string())),
            ..Default::default()
        },
    );
    assert_eq!(
        w.state(&default),
        ("pending".to_string(), Some("tier".to_string()))
    );
    for h in &hosts {
        assert!(w.applied(h), "the earlier hosts stay applied");
    }
    // the held default is exactly one review line, grouped by value
    let groups = review::groups(&w.store).expect("groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].ops, vec![default.hash()]);
    assert_eq!(groups[0].author, w1.device());
    assert!(
        groups[0].summary.contains("default_forward_agent = true"),
        "{}",
        groups[0].summary
    );
    assert!(
        groups[0]
            .summary
            .contains("default_proxy_jump = jump.example"),
        "{}",
        groups[0].summary
    );
    assert!(!groups[0].paged);
    // approving applies it and leaves the hosts alone
    assert_eq!(
        review::approve_group(&w.store, &groups[0].id).expect("approve"),
        1
    );
    assert_eq!(w.state(&default).0, "approved");
    for h in &hosts {
        assert!(w.applied(h));
    }
}

/// Design 5.2 (a `HostPin` that first appears on an existing host is tier B) and the contract of 3.3: the state
/// is a function of the set of ops. A pin that arrives before its host and one that arrives after it must end the
/// same way.
#[test]
fn host_pin_tier_independent_of_arrival_order() {
    let (mut w, owner) = share_world();
    let w1 = w.actor("w1");
    w.add_member(&owner, &w1, Role::Writer);
    let (seq, _) = w.next_of(&w1);
    let uid = ids::creator_uid(&w1.device(), seq + 1).expect("device id");
    let pin = w.op(
        &w1,
        TeamOp::HostPin {
            host_uid: uid,
            fp: [9u8; 32],
        },
    );
    let host_op = w.op_body(
        &w1,
        OpBody::HostUpsert {
            host_uid: uid,
            fields: HostFields {
                name: Some("late".to_string()),
                address: Some("late.example".to_string()),
                ..Default::default()
            },
        },
    );
    let pin_first = w.replay(&[], 1);
    let mut pin_first = pin_first;
    for op in creation_order(&w) {
        pin_first.feed_one(&op);
    }
    pin_first.feed_one(&pin);
    pin_first.feed_one(&host_op);
    let mut host_first = w.replay(&[], 1);
    for op in creation_order(&w) {
        host_first.feed_one(&op);
    }
    host_first.feed_one(&host_op);
    host_first.feed_one(&pin);
    let all = [pin.clone(), host_op.clone()];
    let at_once = {
        let mut x = w.replay(&[], 1);
        for op in creation_order(&w) {
            x.feed_one(&op);
        }
        x.feed(&all);
        x
    };
    assert_eq!(
        pin_first.state(&pin),
        host_first.state(&pin),
        "the pin's state depends on which arrived first"
    );
    assert_eq!(at_once.state(&pin), host_first.state(&pin));
    assert_eq!(pin_first.hash(), host_first.hash());
}

#[test]
fn authority_state_independent_of_now_and_first() {
    for (name, base) in [
        ("content-mixed", content_mixed()),
        ("basic-share", basic_share()),
        ("recovery", recovery_roster()),
    ] {
        let ops = creation_order(&base);
        let a = base.replay(&ops, 3);
        let b = base.replay(&ops, 3);
        let (kind, domain) = (a.kind, a.domain);
        a.store
            .with_conn(|c| authority::update_local_tables(c, 1_000))
            .expect("update_local_tables a");
        b.store
            .with_conn(|c| {
                c.execute("UPDATE sync_ops SET received_at = received_at + 987654", [])?;
                authority::update_local_tables(c, 9_999_999)
            })
            .expect("update_local_tables b");
        let ta = a
            .store
            .with_conn(|c| authority::settle(c, kind, domain))
            .expect("settle a");
        let tb = b
            .store
            .with_conn(|c| authority::settle(c, kind, domain))
            .expect("settle b");
        assert!(
            ta.is_empty() && tb.is_empty(),
            "{name}: a settle after the feed changes nothing ({} and {})",
            ta.len(),
            tb.len()
        );
        assert_eq!(
            a.hash(),
            b.hash(),
            "{name}: the projection ignores the clock and the arrival times"
        );
        assert_eq!(diff(&states(&a), &states(&b)), None, "{name}");
        let first = |w: &W| -> Vec<i64> {
            w.store
                .with_conn(|c| {
                    let mut s =
                        c.prepare("SELECT first_seen FROM team_first_seen ORDER BY host_uid")?;
                    let rows = s.query_map([], |r| r.get::<_, i64>(0))?;
                    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .expect("first_seen")
        };
        if name == "content-mixed" {
            let (fa, fb) = (first(&a), first(&b));
            assert!(
                !fa.is_empty() && fa.iter().all(|t| *t == 1_000),
                "{name}: local first-seen times of a: {fa:?}"
            );
            assert!(
                fb.iter().all(|t| *t == 9_999_999),
                "{name}: local first-seen times of b: {fb:?}"
            );
        }
    }
}

#[test]
fn settle_idempotent() {
    for (name, w) in all_logs() {
        let before = (w.hash(), states(&w));
        let (kind, domain) = (w.kind, w.domain);
        let ts = w
            .store
            .with_conn(|c| authority::settle(c, kind, domain))
            .expect("settle");
        assert!(
            ts.is_empty(),
            "{name}: a second settle returned {} transitions",
            ts.len()
        );
        assert_eq!(w.hash(), before.0, "{name}");
        assert_eq!(diff(&states(&w), &before.1), None, "{name}");
    }
}

/// Void -> Applied: the cut that voided the ops is itself voided by a later cut of its signer.
#[test]
fn void_to_applied_when_cut_is_voided() {
    let (mut w, owner) = W::roster(Preset::Small);
    let (a1, wes, wes2) = (w.actor("a1"), w.actor("wes"), w.actor("wes2"));
    w.add_member(&owner, &a1, Role::Admin);
    w.add_member(&owner, &wes, Role::Writer);
    let cut_w = w.cut_member_at(&a1, &wes, Some(0));
    w.feed_one(&cut_w);
    let member = w.member_of(&wes);
    let basis = w.grant(&wes);
    let wadd = w.op(
        &wes,
        TeamOp::MemberDeviceAdd {
            member,
            device: wes2.public(),
            name: "wes2".to_string(),
            via_recovery: false,
            basis,
        },
    );
    w.feed_one(&wadd);
    assert_eq!(w.state(&cut_w).0, "applied");
    assert_eq!(w.void_code(&wadd).as_deref(), Some("cut"));
    let before = w.hash();
    let cut_a = w.cut_member_at(&owner, &a1, Some(0));
    w.feed_one(&cut_a);
    assert_eq!(
        w.void_code(&cut_w).as_deref(),
        Some("cut"),
        "the cut of a cut admin is void"
    );
    assert!(w.applied(&wadd), "what it voided is restored");
    assert!(w.applied(&cut_a));
    assert_ne!(w.hash(), before);
    let rows = roster::members(&w.store).expect("members");
    let wes2_row = rows
        .iter()
        .find(|r| r.device == wes2.device())
        .expect("wes2 joined");
    assert_eq!(wes2_row.member_name, "wes");
}

/// A human's Approved never saves an op whose author is cut below it.
#[test]
fn approved_op_of_later_cut_author_is_void() {
    let (mut w, owner) = share_world();
    let wes = w.actor("wes");
    w.add_member(&owner, &wes, Role::Writer);
    let (dangerous, _) = host(&mut w, &wes, "danger", |f| {
        f.remote_command = Some(Some("rm -rf /".to_string()))
    });
    assert_eq!(
        w.state(&dangerous),
        ("pending".to_string(), Some("tier".to_string()))
    );
    w.decide(&dangerous, true);
    w.settle_now();
    assert_eq!(w.state(&dangerous), ("approved".to_string(), None));
    let cut = w.cut_member_at(&owner, &wes, Some(0));
    w.feed_one(&cut);
    assert_eq!(
        w.state(&dangerous),
        ("void".to_string(), Some("team-void:cut".to_string()))
    );
    // and a Rejected op of a cut author is void too
    let (second, _) = host(&mut w, &wes, "other", |f| {
        f.forward_agent = Some(Some(true))
    });
    w.decide(&second, false);
    w.settle_now();
    assert_eq!(
        w.state(&second),
        ("void".to_string(), Some("team-void:cut".to_string()))
    );
}

/// `settle` rebuilds the derived tables and the `sync_devices` projection; the six local tables are not touched.
#[test]
fn settle_preserves_local_tables() {
    let mut w = content_mixed();
    let uid = [0x77u8; 16];
    w.store
        .with_conn(|c| {
            c.execute("INSERT INTO team_first_seen (host_uid, first_seen) VALUES (?1, 4242)", params![&uid[..]])?;
            c.execute("INSERT INTO team_approved_hops (host_uid, approved_at, via) VALUES (?1, 4343, 'person')", params![&uid[..]])?;
            c.execute(
                "INSERT INTO team_seen (device_id, counter, ts, heads, sig, received_at) VALUES ('1111111111111111', 7, 4444, X'0102', X'0304', 4545)",
                [],
            )?;
            c.execute(
                "INSERT INTO team_forks (device_id, seq, op_a, op_b) VALUES ('2222222222222222', 5, X'0a', X'0b')",
                [],
            )?;
            c.execute("INSERT INTO team_device_format (device_id, team_format, at) VALUES ('3333333333333333', 1, 4646)", [])?;
            c.execute("INSERT INTO team_hub_heads (device_id, seq, op_hash) VALUES ('4444444444444444', 9, X'0c')", [])?;
            Ok(())
        })
        .expect("seed local tables");
    let dump = |w: &W| -> Vec<String> {
        w.store
            .with_conn(|c| {
                let mut out = Vec::new();
                for sql in [
                    "SELECT group_concat(hex(host_uid) || ':' || first_seen) FROM team_first_seen",
                    "SELECT group_concat(hex(host_uid) || ':' || approved_at || ':' || via) FROM team_approved_hops",
                    "SELECT group_concat(device_id || ':' || counter || ':' || ts || ':' || hex(heads) || ':' || hex(sig) || ':' || received_at) FROM team_seen",
                    "SELECT group_concat(device_id || ':' || seq || ':' || hex(op_a) || ':' || hex(op_b)) FROM team_forks",
                    "SELECT group_concat(device_id || ':' || team_format || ':' || at) FROM team_device_format",
                    "SELECT group_concat(device_id || ':' || seq || ':' || hex(op_hash)) FROM team_hub_heads",
                ] {
                    out.push(c.query_row(sql, [], |r| r.get::<_, Option<String>>(0))?.unwrap_or_default());
                }
                Ok(out)
            })
            .expect("dump")
    };
    let before = dump(&w);
    assert!(
        before.iter().all(|s| !s.is_empty()),
        "every local table was seeded: {before:?}"
    );
    let hash = w.hash();
    w.settle_now();
    w.settle_now();
    assert_eq!(dump(&w), before);
    assert_eq!(
        w.hash(),
        hash,
        "local tables and fork evidence of an unrelated device are not in the projection"
    );
}
