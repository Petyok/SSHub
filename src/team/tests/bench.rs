//! Benchmarks of the team engine (ignored by default; run in release):
//! `cargo test --release --lib team::tests:: -- --ignored first_sync_20000_ops settle_20000_ops_full`.
//! A space of 80 writers, 500 hosts, about 300 authority ops and 20 000 ops in all.

use std::time::{Duration, Instant};

use sshub_sync_proto::oplog::{HostFields, Op, OpBody};
use sshub_sync_proto::team::*;

use super::authority::harness::{Actor, W};
use crate::sync::oplog::merge::SETTLES;
use crate::sync::protocol::{ingest_ops, RoundSummary};

const TOTAL: usize = 20_000;
const MEMBERS: usize = 80;
/// Whole first sync, one third of the 120 s round timeout; the first measurement may lower it, never raise it.
const FIRST_SYNC_MAX: Duration = Duration::from_secs(40);
const FULL_SETTLE_MAX: Duration = Duration::from_secs(5);

/// The log, fed to the sender's store with ONE settle; returns it and the number of authority ops.
fn big_log() -> (W, usize) {
    let (roster, owner) = W::roster(Preset::Small);
    let mut w = W::share_of(&roster, &owner);
    let members: Vec<Actor> = (0..MEMBERS).map(|i| w.actor(&format!("m{i}"))).collect();
    for m in &members {
        w.add_member(&owner, m, Role::Writer);
    }
    let mut authority = 1 + MEMBERS;
    for i in 0..220 {
        let basis = w.grant(&owner);
        let op = w.op(
            &owner,
            TeamOp::SpacePolicySet {
                share: w.domain,
                allow: vec![format!("p{}", i % 7)],
                basis,
            },
        );
        w.feed_one(&op);
        authority += 1;
    }
    let per = (TOTAL - authority) / MEMBERS;
    let mut ops: Vec<Op> = Vec::with_capacity(TOTAL);
    for m in &members {
        let mut uids = Vec::new();
        for i in 0..per {
            let (uid, fields) = if i < 6 {
                let uid = w.new_uid(m);
                uids.push(uid);
                (
                    uid,
                    HostFields {
                        name: Some(format!("{}-h{i}", m.name)),
                        address: Some("h.example".into()),
                        ..Default::default()
                    },
                )
            } else {
                (
                    uids[i % uids.len()],
                    HostFields {
                        notes: Some(Some(format!("n{i}"))),
                        ..Default::default()
                    },
                )
            };
            ops.push(w.op_body(
                m,
                OpBody::HostUpsert {
                    host_uid: uid,
                    fields,
                },
            ));
        }
    }
    w.feed(&ops);
    (w, authority)
}

#[test]
#[ignore = "benchmark: run in release"]
fn settle_20000_ops_full() {
    let (mut w, _) = big_log();
    let n = w.all_ops().len();
    assert!(n >= TOTAL - MEMBERS, "{n} ops");
    let t = Instant::now();
    w.settle_now();
    let took = t.elapsed();
    eprintln!("full settle of {n} ops: {took:?}");
    assert!(took <= FULL_SETTLE_MAX, "full settle took {took:?}");
}

#[test]
#[ignore = "benchmark: run in release"]
fn first_sync_20000_ops() {
    let (w, authority) = big_log();
    let client = w.replay(&[], 1);
    let mut sum = RoundSummary::default();
    let before = SETTLES.with(|n| n.get());
    let t = Instant::now();
    // what a team round does after `Heads`: ask for every tail beyond ours, ingest as it arrives
    for _ in 0..64 {
        let mine: std::collections::HashMap<_, _> = client
            .store
            .sync_chain_heads()
            .unwrap()
            .into_iter()
            .map(|(d, s, _)| (d, s))
            .collect();
        let mut ops = Vec::new();
        for (dev, seq, _) in w.store.sync_chain_heads().unwrap() {
            let have = mine.get(&dev).copied().unwrap_or(0);
            if seq > have {
                ops.extend(w.store.sync_chain_tail(&dev, have).unwrap());
            }
        }
        if ops.is_empty() {
            break;
        }
        ingest_ops(&client.store, ops, &mut sum).unwrap();
    }
    let took = t.elapsed();
    let settles = SETTLES.with(|n| n.get()) - before;
    eprintln!(
        "first sync: {took:?}, {settles} settles, {} applied, {} rejected {:?}",
        sum.applied, sum.rejected, sum.reject_reasons
    );
    assert_eq!(
        client.hash(),
        w.hash(),
        "the client ends in the sender's state"
    );
    assert!(took <= FIRST_SYNC_MAX, "first sync took {took:?}");
    assert!(
        settles <= 40 + authority,
        "{settles} settles for {TOTAL} ops"
    );
}
