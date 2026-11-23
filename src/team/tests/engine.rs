//! Tests of the team engine in `sync::oplog` (plan 2.2 P1): ingest, the one settle per chunk, the
//! review branch, local append, fork evidence. Worlds come from lane A's harness; the receiver is a
//! fresh store of the same domain fed through the real `sync_ingest*` surface.

use rusqlite::params;
use sshub_sync_proto::oplog::{HostFields, Op, OpBody};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::Uid;

use super::authority::harness::{Actor, W};
use crate::store::LauncherStore;
use crate::sync::oplog::IngestOutcome;

fn host_body(uid: Uid, name: &str, f: impl FnOnce(&mut HostFields)) -> OpBody {
    let mut fields = HostFields {
        name: Some(name.to_string()),
        address: Some(format!("{name}.example")),
        ..Default::default()
    };
    f(&mut fields);
    OpBody::HostUpsert {
        host_uid: uid,
        fields,
    }
}

/// A share world: creator (admin), a writer and a reader, all added and settled in the SENDER.
struct Share {
    w: W,
    admin: Actor,
    writer: Actor,
    reader: Actor,
}

fn share() -> Share {
    let (roster, owner) = W::roster(Preset::Small);
    let mut w = W::share_of(&roster, &owner);
    let writer = w.actor("writer");
    let reader = w.actor("reader");
    w.add_member(&owner, &writer, Role::Writer);
    w.add_member(&owner, &reader, Role::Reader);
    Share {
        w,
        admin: owner,
        writer,
        reader,
    }
}

fn in_order(ops: &[Op]) -> Vec<Op> {
    let mut v = ops.to_vec();
    v.sort_by_key(|o| (o.lamport, o.device_id.clone(), o.seq));
    v
}

/// Every op one at a time, creation order (an author is known once its add op settled).
fn ingest_all(r: &LauncherStore, ops: &[Op]) -> Vec<IngestOutcome> {
    in_order(ops)
        .into_iter()
        .map(|o| r.sync_ingest(o).expect("ingest"))
        .collect()
}

fn state_of(r: &LauncherStore, op: &Op) -> (String, Option<String>) {
    r.with_conn(|c| {
        Ok(c.query_row(
            "SELECT state, reason FROM sync_ops WHERE op_hash = ?1",
            params![&op.hash()[..]],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )?)
    })
    .expect("state")
}

fn count(r: &LauncherStore, sql: &str) -> i64 {
    r.with_conn(|c| Ok(c.query_row(sql, [], |x| x.get(0))?))
        .expect("count")
}

fn rejected(o: &IngestOutcome) -> &str {
    match o {
        IngestOutcome::Rejected(m) => m,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn ingest_team_wrong_domain() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let other = Some([9u8; 8]);
    let uid = s.w.new_uid(&s.writer);
    let op =
        s.w.op_in_domain(&s.writer, host_body(uid, "h", |_| {}), other);
    assert_eq!(
        rejected(&r.store.sync_ingest(op).unwrap()),
        "domain mismatch"
    );
    let personal = s.w.op_in_domain(
        &s.writer,
        host_body(s.w.new_uid(&s.writer), "h2", |_| {}),
        None,
    );
    assert_eq!(
        rejected(&r.store.sync_ingest(personal).unwrap()),
        "domain mismatch"
    );
}

#[test]
fn team_db_refuses_personal_only_body() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let op = s.w.op_body(
        &s.admin,
        OpBody::DeviceRevoke {
            device_id: s.writer.device(),
        },
    );
    assert_eq!(
        rejected(&r.store.sync_ingest(op).unwrap()),
        "not allowed here"
    );
    // a roster-only body in a share
    let op = s.w.op(
        &s.admin,
        TeamOp::InviteRevoke {
            invite: DomainId([1; 8]),
        },
    );
    assert_eq!(
        rejected(&r.store.sync_ingest(op).unwrap()),
        "not allowed here"
    );
}

#[test]
fn personal_db_refuses_team_body() {
    let mut s = share();
    let personal = LauncherStore::open_in_memory().unwrap();
    let body = OpBody::Team(TeamOp::InviteRevoke {
        invite: DomainId([1; 8]),
    });
    // a team-stamped op and an unstamped team body: both refused before any author lookup
    let stamped = s.w.op_in_domain(&s.admin, body.clone(), Some([1; 8]));
    assert_eq!(
        rejected(&personal.sync_ingest(stamped).unwrap()),
        "domain mismatch"
    );
    let bare = s.w.op_in_domain(&s.admin, body, None);
    assert_eq!(
        rejected(&personal.sync_ingest(bare).unwrap()),
        "not allowed here"
    );
}

#[test]
fn ingest_unknown_author_is_gap_not_quarantine() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    let stranger = s.w.actor("stranger");
    let op =
        s.w.op_body(&stranger, host_body(s.w.new_uid(&stranger), "x", |_| {}));
    let out = r.store.sync_ingest(op).unwrap();
    assert!(rejected(&out).starts_with("gap: unknown author"), "{out:?}");
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_ops"), 0);
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_pending_ops"), 0);
}

#[test]
fn ingest_void_keeps_chain_contiguous() {
    let mut s = share();
    let mut ops = Vec::new();
    for i in 0..3 {
        let uid = s.w.new_uid(&s.reader);
        let op =
            s.w.op_body(&s.reader, host_body(uid, &format!("h{i}"), |_| {}));
        s.w.feed_one(&op);
        ops.push(op);
    }
    let r = s.w.replay(&[], 1);
    let sent: Vec<Op> = s.w.all_ops();
    let outs = ingest_all(&r.store, &sent);
    assert!(
        outs.iter().all(|o| matches!(o, IngestOutcome::Applied)),
        "{outs:?}"
    );
    for (i, op) in ops.iter().enumerate() {
        let (st, why) = state_of(&r.store, op);
        assert_eq!(st, "void", "reader op {i}");
        assert!(why.unwrap().starts_with("team-void:"));
    }
    assert_eq!(
        count(
            &r.store,
            &format!(
                "SELECT MAX(seq) FROM sync_ops WHERE device_id = '{}'",
                s.reader.device()
            )
        ),
        3
    );
}

/// Make `device` look like it has stored `n` ops: a chain head at seq `n` (a team chain is contiguous, so
/// the heads carry the counts). `sibling_of` adds the device as another device of that device's member.
fn pad(r: &LauncherStore, device: &str, n: i64, sibling_of: Option<&str>) {
    r.with_conn(|c| {
        if let Some(of) = sibling_of {
            c.execute(
                "INSERT INTO team_members (device_id, member_id, name, role, from_seq, basis_op, basis_dev, chain_len,
                     state, is_recovery, via_recovery, cut_op, cut_last_seq, cut_at, added_op, grant_op)
                 SELECT ?1, member_id, name, role, from_seq, basis_op, basis_dev, chain_len, state, is_recovery,
                     via_recovery, cut_op, cut_last_seq, cut_at, added_op, grant_op FROM team_members WHERE device_id = ?2",
                params![device, of],
            )?;
        }
        c.execute(
            "INSERT OR REPLACE INTO sync_chain_heads (device_id, seq, op_hash, lamport) VALUES (?1, ?2, zeroblob(32), 1)",
            params![device, n],
        )?;
        Ok(())
    })
    .expect("pad");
}

#[test]
fn ingest_over_quota_is_reject_not_pending() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    // another device of the writer's member already holds 5000 ops: the member is at his cap
    pad(&r.store, &"e".repeat(16), 5_000, Some(&s.writer.device()));
    let op =
        s.w.op_body(&s.writer, host_body(s.w.new_uid(&s.writer), "over", |_| {}));
    assert_eq!(rejected(&r.store.sync_ingest(op).unwrap()), "over quota");
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_pending_ops"), 0);
}

#[test]
fn ingest_domain_full_rejects_at_cap() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let have = count(&r.store, "SELECT SUM(seq) FROM sync_chain_heads");
    pad(&r.store, &"f".repeat(16), 30_000 - have, None);
    let op =
        s.w.op_body(&s.writer, host_body(s.w.new_uid(&s.writer), "full", |_| {}));
    assert_eq!(rejected(&r.store.sync_ingest(op).unwrap()), "domain full");
}

#[test]
fn team_held_has_no_pending_row() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    // an admin op whose basis op has not arrived
    let missing = GrantRef {
        op: [0xAB; 32],
        device: s.admin.device(),
    };
    let op = s.w.op(
        &s.admin,
        TeamOp::SpacePolicySet {
            share: s.w.domain,
            allow: Vec::new(),
            basis: missing,
        },
    );
    let out = r.store.sync_ingest(op.clone()).unwrap();
    assert!(matches!(out, IngestOutcome::Pending), "{out:?}");
    assert_eq!(
        state_of(&r.store, &op),
        ("pending".into(), Some("team-held".into()))
    );
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_pending_ops"), 0);
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM team_held"), 1);
}

fn tier_b(s: &mut Share) -> Op {
    let uid = s.w.new_uid(&s.writer);
    let op = s.w.op_body(
        &s.writer,
        host_body(uid, "risky", |f| f.proxy_jump = Some(Some("evil".into()))),
    );
    s.w.feed_one(&op);
    op
}

#[test]
fn approved_tier_b_stays_applied_after_resettle() {
    let mut s = share();
    let op = tier_b(&mut s);
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    assert_eq!(
        state_of(&r.store, &op),
        ("pending".into(), Some("tier".into()))
    );
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_pending_ops"), 1);
    r.store.sync_resolve_pending(&op.hash(), true).unwrap();
    assert_eq!(state_of(&r.store, &op).0, "approved");
    // another chunk forces a full settle: the decision survives
    let more = s.w.op_body(
        &s.writer,
        host_body(s.w.new_uid(&s.writer), "plain", |_| {}),
    );
    r.store.sync_ingest(more).unwrap();
    assert_eq!(state_of(&r.store, &op).0, "approved");
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_pending_ops"), 0);
}

#[test]
fn rejected_stays_rejected_after_resettle() {
    let mut s = share();
    let op = tier_b(&mut s);
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    r.store.sync_resolve_pending(&op.hash(), false).unwrap();
    let more = s.w.op_body(
        &s.writer,
        host_body(s.w.new_uid(&s.writer), "plain", |_| {}),
    );
    r.store.sync_ingest(more).unwrap();
    assert_eq!(state_of(&r.store, &op).0, "rejected");
}

#[test]
fn approved_op_of_later_cut_author_is_void() {
    let mut s = share();
    let op = tier_b(&mut s);
    let cut = s.w.cut_member_at(&s.admin, &s.writer, Some(0));
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    r.store.sync_resolve_pending(&op.hash(), true).unwrap();
    assert_eq!(state_of(&r.store, &op).0, "approved");
    r.store.sync_ingest(cut).unwrap();
    let (st, why) = state_of(&r.store, &op);
    assert_eq!(st, "void", "a valid cut dominates a human Approved");
    assert!(why.unwrap().starts_with("team-void:"));
}

#[test]
fn resolve_refuses_an_op_that_is_not_waiting_for_review() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let op =
        s.w.op_body(&s.reader, host_body(s.w.new_uid(&s.reader), "v", |_| {}));
    r.store.sync_ingest(op.clone()).unwrap();
    assert!(r.store.sync_resolve_pending(&op.hash(), true).is_err());
}

#[test]
fn team_db_has_no_sync_writes_or_pair_rows() {
    let mut s = share();
    for i in 0..20 {
        let uid = s.w.new_uid(&s.writer);
        let op =
            s.w.op_body(&s.writer, host_body(uid, &format!("h{i}"), |_| {}));
        s.w.feed_one(&op);
    }
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM sync_writes"), 0);
    assert_eq!(
        count(
            &r.store,
            "SELECT COUNT(*) FROM sync_meta WHERE key LIKE 'pair:%'"
        ),
        0
    );
}

#[test]
fn batch_ingest_settles_a_chunk_and_matches_one_by_one() {
    let mut s = share();
    for i in 0..30 {
        let uid = s.w.new_uid(&s.writer);
        let op =
            s.w.op_body(&s.writer, host_body(uid, &format!("h{i}"), |_| {}));
        s.w.feed_one(&op);
    }
    let sent = in_order(&s.w.all_ops());
    let (a, b) = (s.w.replay(&[], 1), s.w.replay(&[], 1));
    // authority-bearing prefix one by one, then the content as ONE chunk
    let split = sent
        .iter()
        .position(|o| matches!(o.body, OpBody::HostUpsert { .. }))
        .unwrap();
    ingest_all(&a.store, &sent);
    ingest_all(&b.store, &sent[..split]);
    let outs = b.store.sync_ingest_batch(sent[split..].to_vec()).unwrap();
    assert!(
        outs.iter().all(|o| matches!(o, IngestOutcome::Applied)),
        "{outs:?}"
    );
    assert_eq!(a.hash(), b.hash());
    assert_eq!(
        count(
            &a.store,
            "SELECT COUNT(*) FROM sync_ops WHERE state = 'applied'"
        ),
        count(
            &b.store,
            "SELECT COUNT(*) FROM sync_ops WHERE state = 'applied'"
        )
    );
}

// ------------------------------------------------------------------------------------ local append

#[test]
fn local_append_of_disallowed_body_refused_before_signing() {
    let s = share();
    let before = count(&s.w.store, "SELECT COUNT(*) FROM sync_ops");
    let err =
        s.w.store
            .sync_append_local(
                &s.admin.id,
                OpBody::DeviceRevoke {
                    device_id: s.writer.device(),
                },
            )
            .unwrap_err();
    assert!(err.to_string().contains("not allowed"), "{err}");
    assert_eq!(count(&s.w.store, "SELECT COUNT(*) FROM sync_ops"), before);
}

#[test]
fn local_append_requires_active_member_or_relay_row() {
    let s = share();
    let stranger = Actor::new("stranger");
    let err =
        s.w.store
            .sync_append_local(&stranger.id, host_body([7; 16], "x", |_| {}))
            .unwrap_err();
    assert!(err.to_string().contains("not an active member"), "{err}");
}

#[test]
fn local_reader_append_is_void_chain_contiguous() {
    let s = share();
    let mut ops = Vec::new();
    for i in 0..2u8 {
        let op =
            s.w.store
                .sync_append_local_with(&s.reader.id, |seq| {
                    let uid = ids::creator_uid(&s.reader.device(), seq).unwrap();
                    Ok(host_body(uid, &format!("r{i}"), |_| {}))
                })
                .unwrap();
        ops.push(op);
    }
    assert_eq!(ops[1].seq, ops[0].seq + 1);
    for op in &ops {
        let (st, why) = state_of(&s.w.store, op);
        assert_eq!(st, "void");
        assert!(why.unwrap().starts_with("team-void:"));
    }
}

#[test]
fn append_with_derives_uid_from_the_op_seq() {
    let s = share();
    let op =
        s.w.store
            .sync_append_local_with(&s.writer.id, |seq| {
                let uid = ids::creator_uid(&s.writer.device(), seq).unwrap();
                Ok(host_body(uid, "mine", |_| {}))
            })
            .unwrap();
    assert_eq!(state_of(&s.w.store, &op), ("applied".into(), None));
    assert_eq!(op.domain, Some(s.w.domain.0));
}

#[test]
fn batch_append_one_transaction_contiguous_seqs() {
    let s = share();
    let ops =
        s.w.store
            .sync_append_local_batch_with(&s.writer.id, 5, |seqs, i| {
                let uid = ids::creator_uid(&s.writer.device(), seqs[i]).unwrap();
                Ok(host_body(uid, &format!("b{i}"), |_| {}))
            })
            .unwrap();
    assert_eq!(ops.len(), 5);
    for w in ops.windows(2) {
        assert_eq!(w[1].seq, w[0].seq + 1);
        assert_eq!(w[1].prev_hash, w[0].hash());
    }
    for op in &ops {
        assert_eq!(state_of(&s.w.store, op).0, "applied");
    }
}

#[test]
fn local_append_at_the_member_cap_is_refused_with_the_plain_text() {
    let s = share();
    pad(&s.w.store, &"e".repeat(16), 5_000, Some(&s.writer.device()));
    let err =
        s.w.store
            .sync_append_local(&s.writer.id, host_body([8; 16], "x", |_| {}))
            .unwrap_err();
    assert!(
        err.to_string()
            .contains("you have reached the limit of 5 000 changes"),
        "{err}"
    );
}

// ------------------------------------------------------------------------------------------- forks

#[test]
fn fork_does_not_set_compromised_in_team_db() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let uid = s.w.new_uid(&s.writer);
    let seq = s.w.next_of(&s.writer).0;
    let a = s.w.op_body(&s.writer, host_body(uid, "a", |_| {}));
    let b = s.w.op_forged(
        &s.writer,
        seq,
        a.lamport,
        a.prev_hash,
        host_body(uid, "b", |_| {}),
    );
    assert!(matches!(
        r.store.sync_ingest(a.clone()).unwrap(),
        IngestOutcome::Applied
    ));
    assert!(matches!(
        r.store.sync_ingest(b).unwrap(),
        IngestOutcome::ForkProof(..)
    ));
    let status: String = r
        .store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT status FROM sync_devices WHERE device_id = ?1",
                params![s.writer.device()],
                |x| x.get(0),
            )?)
        })
        .unwrap();
    assert_ne!(status, "compromised");
    assert_eq!(count(&r.store, "SELECT COUNT(*) FROM team_forks"), 1);
    // the author's ops from the fork seq on are void, by the next settle
    let c =
        s.w.op_body(&s.writer, host_body(s.w.new_uid(&s.writer), "c", |_| {}));
    r.store.sync_ingest(c.clone()).unwrap();
    assert_eq!(
        state_of(&r.store, &a),
        ("void".into(), Some("team-void:fork".into()))
    );
    assert_eq!(state_of(&r.store, &c).0, "void");
}

// ------------------------------------------------------------------------------------ name collisions

fn named(r: &LauncherStore, name: &str) -> Vec<String> {
    r.with_conn(|c| {
        let mut s = c.prepare("SELECT hex(uid) FROM hosts WHERE name = ?1 ORDER BY 1")?;
        let rows = s.query_map([name], |x| x.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<String>, _>>()?)
    })
    .expect("names")
}

#[test]
fn low_lamport_rename_cannot_take_name() {
    let mut s = share();
    let w2 = s.w.actor("w2");
    let admin = &s.admin;
    s.w.add_member(admin, &w2, Role::Writer);
    let base = s.w.all_ops().iter().map(|o| o.lamport).max().unwrap();
    let (ub, ua) = (s.w.new_uid(&w2), s.w.new_uid(&s.writer));
    let other =
        s.w.op_with_lamport(&w2, host_body(ub, "other", |_| {}), base + 1);
    // the rename carries a lamport below the creation of the host that already holds "web"
    let rename =
        s.w.op_with_lamport(&w2, host_body(ub, "web", |_| {}), base + 3);
    let web =
        s.w.op_with_lamport(&s.writer, host_body(ua, "web", |_| {}), base + 10);
    let setup = s.w.all_ops();
    // both arrival orders give the same states: the claims wait on every device, neither holds the name
    for order in [[&web, &other, &rename], [&other, &rename, &web]] {
        let r = s.w.replay(&[], 1);
        ingest_all(&r.store, &setup);
        for op in order {
            r.store.sync_ingest(op.clone()).unwrap();
        }
        assert_eq!(
            state_of(&r.store, &rename),
            ("pending".into(), Some("tier".into()))
        );
        assert_eq!(
            state_of(&r.store, &web),
            ("pending".into(), Some("tier".into()))
        );
        assert_eq!(state_of(&r.store, &other).0, "applied");
        assert!(
            named(&r.store, "web").is_empty(),
            "the rename took the name"
        );
        // a person approves the older holder: it keeps the name, the rename stays held
        r.store.sync_resolve_pending(&web.hash(), true).unwrap();
        assert_eq!(state_of(&r.store, &web).0, "approved");
        assert_eq!(state_of(&r.store, &rename).0, "pending");
        assert_eq!(named(&r.store, "web").len(), 1);
    }
}

// ------------------------------------------------------------------------------------ content rules

use sshub_sync_proto::oplog::tier::{FieldClass, GROUP_FIELDS, HOST_FIELDS, IDENTITY_FIELDS};
use sshub_sync_proto::oplog::{GroupFields, IdentityFields};
use sshub_sync_proto::team::static_rules::check_share_content;
use sshub_sync_proto::uid::{DEFAULT_IDENTITY_UID, FAVORITES_GROUP_UID};

/// A host patch that sets exactly the table field `name`; `None` for a table name the struct does not carry
/// (a local-only row id or display column).
fn host_with(name: &str) -> Option<HostFields> {
    let mut f = HostFields::default();
    match name {
        "name" => f.name = Some("n".into()),
        "label" => f.label = Some(Some("l".into())),
        "address" => f.address = Some("a".into()),
        "port" => f.port = Some(Some(22)),
        "username" => f.username = Some(Some("u".into())),
        "proxy_jump" => f.proxy_jump = Some(Some("j".into())),
        "forward_agent" => f.forward_agent = Some(Some(true)),
        "remote_command" => f.remote_command = Some(Some("c".into())),
        "transport" => f.transport = Some(Some("ssh".into())),
        "environment" => f.environment = Some(Some("e".into())),
        "os_icon" => f.os_icon = Some(Some("i".into())),
        "tags" => f.tags = Some(vec!["t".into()]),
        "notes" => f.notes = Some(Some("n".into())),
        "favorite" => f.favorite = Some(true),
        "secret_lookup" => f.secret_lookup = Some(Some("s".into())),
        "has_password" => f.has_password = Some(true),
        "group_uids" => f.group_uids = Some(vec![[3; 16]]),
        "identity_uid" => f.identity_uid = Some(Some([4; 16])),
        _ => return None,
    }
    Some(f)
}

fn group_with(name: &str) -> Option<GroupFields> {
    let mut f = GroupFields::default();
    match name {
        "name" => f.name = Some("n".into()),
        "default_identity_uid" => f.default_identity_uid = Some(Some([4; 16])),
        "default_username" => f.default_username = Some(Some("u".into())),
        "default_port" => f.default_port = Some(Some(22)),
        "default_proxy_jump" => f.default_proxy_jump = Some(Some("j".into())),
        "default_transport" => f.default_transport = Some(Some("ssh".into())),
        "default_forward_agent" => f.default_forward_agent = Some(Some(true)),
        "parent_uid" => f.parent_uid = Some(Some([5; 16])),
        _ => return None,
    }
    Some(f)
}

fn identity_with(name: &str) -> Option<IdentityFields> {
    let mut f = IdentityFields::default();
    match name {
        "name" => f.name = Some("n".into()),
        "username" => f.username = Some(Some("u".into())),
        "has_password" => f.has_password = Some(true),
        _ => return None,
    }
    Some(f)
}

/// Every field of the replication tables is either carried by the patch struct (and then judged by the
/// share content rule: only the local-only columns `secret_lookup`, `has_password`, `favorite` are refused)
/// or is a `LocalOnly` name no patch can carry. A new table entry without a case here fails the test.
#[test]
fn static_rules_field_exhaustiveness() {
    let refused = ["secret_lookup", "has_password", "favorite"];
    for (name, class) in HOST_FIELDS {
        match host_with(name) {
            Some(f) => {
                let r = check_share_content(&OpBody::HostUpsert {
                    host_uid: [1; 16],
                    fields: f,
                });
                assert_eq!(
                    r.is_err(),
                    refused.contains(name),
                    "host field {name}: {r:?}"
                );
            }
            None => assert_eq!(
                *class,
                FieldClass::LocalOnly,
                "host field {name} needs a case"
            ),
        }
    }
    for (name, class) in GROUP_FIELDS {
        match group_with(name) {
            Some(f) => assert!(
                check_share_content(&OpBody::GroupUpsert {
                    group_uid: [1; 16],
                    fields: f
                })
                .is_ok(),
                "group field {name}"
            ),
            None => assert_eq!(
                *class,
                FieldClass::LocalOnly,
                "group field {name} needs a case"
            ),
        }
    }
    for (name, class) in IDENTITY_FIELDS {
        match identity_with(name) {
            Some(f) => {
                let r = check_share_content(&OpBody::IdentityUpsert {
                    identity_uid: [1; 16],
                    fields: f,
                });
                assert_eq!(
                    r.is_err(),
                    *name == "has_password",
                    "identity field {name}: {r:?}"
                );
            }
            None => assert_eq!(
                *class,
                FieldClass::LocalOnly,
                "identity field {name} needs a case"
            ),
        }
    }
}

/// A writer's op is ingested, then judged: the share content rule makes it void with a stable code.
fn writer_op_is_void(body: impl FnOnce(&mut Share) -> OpBody, code: &str) {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let b = body(&mut s);
    let op = s.w.op_body(&s.writer, b);
    match r.store.sync_ingest(op.clone()).unwrap() {
        // the personal shape validators may refuse it at the door, which is stricter
        IngestOutcome::Rejected(m) => assert!(m.starts_with("invalid op"), "{m}"),
        IngestOutcome::Applied => {
            assert_eq!(
                state_of(&r.store, &op),
                ("void".into(), Some(format!("team-void:{code}")))
            )
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn share_refuses_secret_lookup_has_password_favorite() {
    for f in ["secret_lookup", "has_password", "favorite"] {
        writer_op_is_void(
            |s| {
                let uid = s.w.new_uid(&s.writer);
                OpBody::HostUpsert {
                    host_uid: uid,
                    fields: host_with(f).unwrap(),
                }
            },
            "local-only-field",
        );
    }
}

#[test]
fn names_no_at_no_slash() {
    for name in ["a@b", "a/b"] {
        writer_op_is_void(
            |s| {
                let uid = s.w.new_uid(&s.writer);
                host_body(uid, name, |_| {})
            },
            "name",
        );
    }
}

#[test]
fn seeded_rows_not_shared() {
    writer_op_is_void(
        |_| OpBody::IdentityUpsert {
            identity_uid: DEFAULT_IDENTITY_UID,
            fields: IdentityFields {
                name: Some("x".into()),
                ..Default::default()
            },
        },
        "seeded-identity",
    );
    writer_op_is_void(
        |s| {
            let uid = s.w.new_uid(&s.writer);
            host_body(uid, "h", |f| f.group_uids = Some(vec![FAVORITES_GROUP_UID]))
        },
        "favorites",
    );
}

#[test]
fn proxy_jump_hops_resolve_in_share() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let hop = ids::creator_uid(&s.writer.device(), s.w.next_of(&s.writer).0).unwrap();
    let bastion = s.w.op_body(&s.writer, host_body(hop, "bastion", |_| {}));
    let wire = format!("#{}", sshub_sync_proto::uid::uid_hex(&hop));
    let db_uid = s.w.new_uid(&s.writer);
    let db = s.w.op_body(
        &s.writer,
        host_body(db_uid, "db", |f| f.proxy_jump = Some(Some(wire))),
    );
    for op in [bastion, db.clone()] {
        r.store.sync_ingest(op).unwrap();
    }
    // a proxy_jump is tier B: a person approves it, then the token renders as the hop's name
    r.store.sync_resolve_pending(&db.hash(), true).unwrap();
    let rendered: Option<String> = r
        .store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT proxy_jump FROM hosts WHERE uid = ?1",
                params![&db_uid[..]],
                |x| x.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rendered.as_deref(), Some("bastion"));
}

// ----------------------------------------------------------------------------- settles, handles, keys

#[test]
fn settle_called_once_per_chunk() {
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let ops: Vec<Op> = (0..50)
        .map(|i| {
            let uid = s.w.new_uid(&s.writer);
            s.w.op_body(&s.writer, host_body(uid, &format!("h{i}"), |_| {}))
        })
        .collect();
    let before = crate::sync::oplog::merge::SETTLES.with(|n| n.get());
    let outs = r.store.sync_ingest_batch(ops).unwrap();
    assert!(
        outs.iter().all(|o| matches!(o, IngestOutcome::Applied)),
        "{outs:?}"
    );
    let used = crate::sync::oplog::merge::SETTLES.with(|n| n.get()) - before;
    assert_eq!(used, 1, "50 ops of one chunk, one settle");
    // an all-rejected chunk settles nothing
    let before = crate::sync::oplog::merge::SETTLES.with(|n| n.get());
    let stranger = Actor::new("stranger");
    let bad = s.w.op_body(&stranger, host_body([6; 16], "x", |_| {}));
    r.store.sync_ingest_batch(vec![bad]).unwrap();
    assert_eq!(crate::sync::oplog::merge::SETTLES.with(|n| n.get()), before);
}

fn test_paths(root: &std::path::Path) -> crate::profile::ProfilePaths {
    crate::profile::ProfilePaths {
        data_root: root.to_path_buf(),
        id: "p1".into(),
        name: "test".into(),
        root: root.to_path_buf(),
        config_file: root.join("config.toml"),
        ssh_config: root.join("ssh_config"),
        compat: false,
    }
}

#[test]
fn two_processes_ingest_same_domain_no_lock_error() {
    let mut s = share();
    let other = s.w.actor("other");
    let admin = &s.admin;
    s.w.add_member(admin, &other, Role::Writer);
    let setup = s.w.all_ops();
    let mut chains: Vec<Vec<Op>> = Vec::new();
    for who in [&s.writer, &other] {
        let ops: Vec<Op> = (0..10)
            .map(|i| {
                let uid = s.w.new_uid(who);
                s.w.op_body(who, host_body(uid, &format!("{}-{i}", who.name), |_| {}))
            })
            .collect();
        chains.push(ops);
    }
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    let (team, domain) = (s.w.team, s.w.domain);
    let first = crate::team::domain::open(
        &paths,
        &team,
        &domain,
        crate::sync::domain_gate::DomainKind::Share,
    )
    .unwrap();
    first
        .with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO sync_meta (key, value) VALUES ('share_creator', ?1)",
                params![s.admin.device().as_bytes()],
            )?;
            Ok(())
        })
        .unwrap();
    ingest_all(&first, &setup);
    // two handles on one file, ten chunks of one op each, at the same time
    let results: Vec<Vec<IngestOutcome>> = std::thread::scope(|sc| {
        let hs: Vec<_> = chains
            .iter()
            .map(|chain| {
                let paths = &paths;
                sc.spawn(move || {
                    let h = crate::team::domain::open(
                        paths,
                        &team,
                        &domain,
                        crate::sync::domain_gate::DomainKind::Share,
                    )
                    .unwrap();
                    chain
                        .iter()
                        .flat_map(|op| h.sync_ingest_batch(vec![op.clone()]).unwrap())
                        .collect()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for outs in results {
        assert!(
            outs.iter().all(|o| matches!(o, IngestOutcome::Applied)),
            "{outs:?}"
        );
    }
    assert_eq!(
        count(
            &first,
            "SELECT COUNT(*) FROM sync_ops WHERE kind = 'HostUpsert'"
        ),
        20
    );
}

#[test]
fn two_teams_two_keys_independent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    let pw = crate::app::tests::MemoryPasswordStore::default();
    let (t1, t2) = (DomainId([1; 8]), DomainId([2; 8]));
    let (k1, k2) = (
        crate::team::domain::identity(&paths, &pw, &t1).unwrap(),
        crate::team::domain::identity(&paths, &pw, &t2).unwrap(),
    );
    assert_ne!(k1.public().device_id(), k2.public().device_id());
    // a key of team one is a stranger in a database of team two
    let mut s = share();
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let mut op = s.w.op_body(&s.writer, host_body([1; 16], "x", |_| {}));
    op.device_id = k1.public().device_id();
    op.signature = k1.sign(&op.canonical_bytes());
    assert!(rejected(&r.store.sync_ingest(op).unwrap()).starts_with("gap: unknown author"));
}

// ------------------------------------------------------------------------ held fields, host still exists

#[test]
fn held_tuple_field_does_not_hide_the_host() {
    let mut s = share();
    let uid = s.w.new_uid(&s.writer);
    let op = s.w.op_body(
        &s.writer,
        host_body(uid, "db1", |f| {
            f.proxy_jump = Some(Some("evil".into()));
            f.notes = Some(Some("prod".into()));
        }),
    );
    s.w.feed_one(&op);
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let row = |r: &LauncherStore| -> Option<(String, String, Option<String>, Option<String>)> {
        r.with_conn(|c| {
            Ok(c.query_row(
                "SELECT name, address, proxy_jump, notes FROM hosts WHERE uid = ?1",
                params![&uid[..]],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)),
            )
            .ok())
        })
        .unwrap()
    };
    // held as a whole op, yet the host exists with its tier A fields and without the held one
    assert_eq!(
        state_of(&r.store, &op),
        ("pending".into(), Some("tier".into()))
    );
    let (name, addr, jump, notes) = row(&r.store).expect("the host exists before approval");
    assert_eq!((name.as_str(), addr.as_str()), ("db1", "db1.example"));
    assert_eq!(notes.as_deref(), Some("prod"));
    assert!(
        jump.as_deref().is_none_or(str::is_empty),
        "held field stays out: {jump:?}"
    );
    assert_eq!(
        crate::team::review::groups(&r.store).unwrap().len(),
        1,
        "one review group"
    );
    // approval brings the held field in
    r.store.sync_resolve_pending(&op.hash(), true).unwrap();
    assert_eq!(row(&r.store).unwrap().2.as_deref(), Some("evil"));
    // a rejected op leaves the tier A part only when another op wrote it; here nothing remains
    let r2 = s.w.replay(&[], 1);
    ingest_all(&r2.store, &s.w.all_ops());
    r2.store.sync_resolve_pending(&op.hash(), false).unwrap();
    assert!(row(&r2.store).is_none(), "a rejected op leaves no host");
}

#[test]
fn share_genesis_is_accepted_after_another_members_op() {
    let mut s = share();
    let uid = s.w.new_uid(&s.writer);
    let host = s.w.op_body(&s.writer, host_body(uid, "early", |_| {}));
    s.w.feed_one(&host);
    let all = in_order(&s.w.all_ops());
    let genesis = all
        .iter()
        .find(|o| o.seq == 1 && o.device_id == s.admin.device())
        .unwrap()
        .clone();
    // a late joiner: only the writer's row was seeded and the log is empty. The pull is ordered by device id, so
    // the writer's op lands in a chunk BEFORE the creator's chain; its settle wipes the seeded row and the log is
    // no longer empty when the creator's seq 1 arrives.
    let r = s.w.replay(&[], 1);
    r.store
        .with_conn(|c| {
            let p = s.writer.public();
            c.execute(
                "INSERT OR IGNORE INTO sync_devices (device_id, ed25519, x25519, mlkem, name, role, attendance, kind, verified_by, last_seen)
                 VALUES (?1, ?2, ?3, ?4, 'seed', 'holder', 'attended', 'terminal', 'sas', 0)",
                params![s.writer.device(), &p.ed25519_pub[..], &p.x25519_pub[..], p.mlkem_pub],
            )?;
            Ok(())
        })
        .unwrap();
    let first = r.store.sync_ingest_batch(vec![host.clone()]).unwrap();
    assert!(
        matches!(first[0], IngestOutcome::Applied | IngestOutcome::Pending),
        "{first:?}"
    );
    let rest: Vec<Op> = all
        .iter()
        .filter(|o| o.hash() != host.hash())
        .cloned()
        .collect();
    // the real pass loop of a round: an op of a device the roster has not settled yet is retried (`gap:`)
    let mut sum = crate::sync::protocol::RoundSummary::default();
    crate::sync::protocol::ingest_ops(&r.store, rest, &mut sum).unwrap();
    assert_eq!(sum.rejected, 0, "{:?}", sum.reject_reasons);
    assert!(sum.gaps.is_empty(), "{:?}", sum.gaps);
    assert_eq!(
        state_of(&r.store, &genesis).0,
        "applied",
        "the creator's genesis was refused"
    );
    assert_eq!(
        count(&r.store, "SELECT COUNT(*) FROM sync_ops"),
        all.len() as i64
    );
    assert_eq!(r.hash(), s.w.hash(), "same state as the sender");
}

// -------------------------------------------------------------------------- Q8: roster devices, self-add

fn set_meta(r: &LauncherStore, key: &str, value: &str) {
    r.with_conn(|c| {
        c.execute(
            "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
            params![key, value.as_bytes()],
        )?;
        Ok(())
    })
    .unwrap();
}

fn get_meta(r: &LauncherStore, key: &str) -> Option<String> {
    r.with_conn(|c| {
        Ok(c.query_row(
            "SELECT value FROM sync_meta WHERE key = ?1",
            params![key],
            |x| x.get::<_, Vec<u8>>(0),
        )
        .ok())
    })
    .unwrap()
    .map(|b| String::from_utf8(b).unwrap())
}

/// After a roster settles, EVERY space database beside it carries the roster's active devices
/// (`team_settle` -> `domain::publish_roster_devices`): the owner and the added writer, not the relay.
#[test]
fn roster_settle_writes_share_roster_devices_into_every_space() {
    let (mut roster, owner) = W::roster(Preset::Small);
    let writer = roster.actor("writer");
    roster.add_member(&owner, &writer, Role::Writer);
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    let team = roster.team;
    let (s1, s2) = (DomainId([0x11; 8]), DomainId([0x22; 8]));
    let spaces: Vec<LauncherStore> = [s1, s2]
        .iter()
        .map(|s| {
            crate::team::domain::open(
                &paths,
                &team,
                s,
                crate::sync::domain_gate::DomainKind::Share,
            )
            .unwrap()
        })
        .collect();
    assert!(get_meta(&spaces[0], "share_roster_devices").is_none());
    let disk = crate::team::domain::open(
        &paths,
        &team,
        &team,
        crate::sync::domain_gate::DomainKind::Roster,
    )
    .unwrap();
    // one chunk: the settle at its end writes the meta
    let ops = in_order(&roster.all_ops());
    // the round's own pass loop: the owner's later ops wait one pass for the genesis settle
    let mut sum = crate::sync::protocol::RoundSummary::default();
    crate::sync::protocol::ingest_ops(&disk, ops, &mut sum).unwrap();
    assert_eq!(sum.rejected, 0, "{:?}", sum.reject_reasons);
    let want: Vec<(String, String, String)> = {
        let mut v = vec![
            (
                owner.device(),
                roster.member_of(&owner).hex(),
                "owner".to_string(),
            ),
            (
                writer.device(),
                roster.member_of(&writer).hex(),
                "writer".to_string(),
            ),
        ];
        v.sort();
        v
    };
    for sp in &spaces {
        let got = get_meta(sp, "share_roster_devices").expect("written into every space");
        let got: Vec<(String, String, String)> = serde_json::from_str(&got).unwrap();
        assert_eq!(got, want);
    }
    // a cut writer leaves the list at the next settle
    let cut = roster.cut_member(&owner, &writer);
    disk.sync_ingest(cut).unwrap();
    let got: Vec<(String, String, String)> =
        serde_json::from_str(&get_meta(&spaces[1], "share_roster_devices").unwrap()).unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, owner.device());
}

fn self_add(s: &mut Share, who: &Actor, members: Vec<ShareMember>, grants: Vec<Grant>) -> Op {
    let basis = s.w.grant(&s.admin);
    s.w.op(
        who,
        TeamOp::ShareMemberAdd {
            share: s.w.domain,
            members,
            history: HistoryMode::Full,
            baseline: [0u8; 32],
            rotate: None,
            pending_rewrap: Vec::new(),
            history_links: Vec::new(),
            grants,
            basis,
        },
    )
}

fn me(who: &Actor, role: Role) -> ShareMember {
    ShareMember {
        member: ids::member_id(&DomainId([9; 8]), &who.public().ed25519_pub),
        device: who.public(),
        name: who.name.clone(),
        role,
        invite: None,
    }
}

/// The self-add shape reaches the authority instead of being refused as an unknown author: only that exact
/// shape, only when `share_roster_devices` lists the signer.
#[test]
fn self_add_of_a_listed_device_reaches_the_authority() {
    let mut s = share();
    let o2 = s.w.actor("o2");
    let other = s.w.actor("other");
    let r = s.w.replay(&[], 1);
    ingest_all(&r.store, &s.w.all_ops());
    let listed = |who: &Actor| {
        format!(
            "[[\"{}\",\"{}\",\"owner\"]]",
            who.device(),
            "0909090909090909"
        )
    };
    let gap = |o: IngestOutcome| match o {
        IngestOutcome::Rejected(m) => m.starts_with("gap: unknown author"),
        _ => false,
    };

    // 1. no list: refused as an unknown author, nothing stored
    let op = self_add(&mut s, &o2, vec![me(&o2, Role::Admin)], vec![]);
    assert!(gap(r.store.sync_ingest(op.clone()).unwrap()));
    assert!(
        !r.store
            .with_conn(|c| Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_ops WHERE op_hash = ?1)",
                params![&op.hash()[..]],
                |x| x.get::<_, bool>(0)
            )?))
            .unwrap(),
        "a refused op is not stored"
    );

    // 2. a list that names a different device: still refused
    set_meta(&r.store, "share_roster_devices", &listed(&other));
    assert!(gap(r.store.sync_ingest(op.clone()).unwrap()));

    // 3. the list names the signer: the op is stored and the authority judges it (here it is NOT valid because
    //    the authority rule of lane A may not be merged; either way it is stored, not a gap)
    set_meta(&r.store, "share_roster_devices", &listed(&o2));
    let out = r.store.sync_ingest(op.clone()).unwrap();
    assert!(!gap(out), "listed signer must reach the authority");
    assert!(r
        .store
        .with_conn(|c| Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_ops WHERE op_hash = ?1)",
            params![&op.hash()[..]],
            |x| x.get::<_, bool>(0)
        )?))
        .unwrap());

    // 4. the shape is bounded: two members, a member that is not the signer, or grants, never pass
    let mut s2 = share();
    let o3 = s2.w.actor("o3");
    let r2 = s2.w.replay(&[], 1);
    ingest_all(&r2.store, &s2.w.all_ops());
    set_meta(&r2.store, "share_roster_devices", &listed(&o3));
    for (label, members, grants) in [
        (
            "two members",
            vec![me(&o3, Role::Admin), me(&other, Role::Writer)],
            vec![],
        ),
        (
            "names another device",
            vec![me(&other, Role::Admin)],
            vec![],
        ),
        (
            "carries grants",
            vec![me(&o3, Role::Admin)],
            vec![Grant {
                device: o3.device(),
                wrapped: vec![1],
            }],
        ),
    ] {
        let op = self_add(&mut s2, &o3, members, grants);
        assert!(gap(r2.store.sync_ingest(op).unwrap()), "{label}");
    }
}
