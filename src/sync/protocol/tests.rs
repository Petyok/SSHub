//! Sync rounds between in-process stores over a pipe pair: honest, reordered, duplicated,
//! malformed and malicious peers; the ratchet and the transcript MAC.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::*;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::oplog::{Attendance, DeviceKind, DeviceRole, HostFields, OpBody, VerifiedBy};
use crate::sync::ratchet::{load_pair, save_pair};

type Hook = Box<dyn FnMut(&mut Value) -> bool + Send>;

/// One end of an in-memory frame pipe. `hook` sees every outgoing frame and may change or drop it.
pub(crate) struct PipeLink {
    tx: Sender<Value>,
    rx: Receiver<Value>,
    timeout: Duration,
    hook: Option<Hook>,
    sent: Arc<AtomicUsize>,
}

pub(crate) fn pipe_pair() -> (PipeLink, PipeLink) {
    let (t1, r1) = channel();
    let (t2, r2) = channel();
    let mk = |tx, rx| PipeLink {
        tx,
        rx,
        // A hang bound only: a 2300 op round ingests its tail while the other end waits, and under a loaded
        // suite that outlasted 20 s (the server's recv timed out, then the client saw "pipe closed").
        timeout: Duration::from_secs(120),
        hook: None,
        sent: Arc::new(AtomicUsize::new(0)),
    };
    (mk(t1, r2), mk(t2, r1))
}

impl PipeLink {
    pub(crate) fn with_timeout(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }

    fn with_hook(mut self, h: impl FnMut(&mut Value) -> bool + Send + 'static) -> Self {
        self.hook = Some(Box::new(h));
        self
    }

    fn counter(&self) -> Arc<AtomicUsize> {
        self.sent.clone()
    }
}

impl SyncLink for PipeLink {
    fn send(&mut self, v: &Value) -> Result<()> {
        let mut v = v.clone();
        self.sent.fetch_add(1, Ordering::SeqCst);
        if let Some(h) = &mut self.hook {
            if !h(&mut v) {
                return Ok(());
            }
        }
        self.tx.send(v).map_err(|_| anyhow!("pipe closed"))
    }

    fn recv(&mut self) -> Result<Value> {
        self.rx.recv_timeout(self.timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => anyhow!("pipe timeout"),
            RecvTimeoutError::Disconnected => anyhow!("pipe closed"),
        })
    }
}

pub(crate) struct Dev {
    pub store: Arc<LauncherStore>,
    pub id: Arc<DeviceIdentity>,
    pub did: DeviceId,
}

impl Dev {
    pub(crate) fn new() -> Self {
        Self::with(Arc::new(DeviceIdentity::generate()))
    }

    pub(crate) fn with(id: Arc<DeviceIdentity>) -> Self {
        let did = id.public().device_id();
        let store = Arc::new(LauncherStore::open_in_memory().unwrap());
        // Most fixtures start after the ceremonies; the tests of the ceremony switch this off.
        crate::sync::ceremony::test_force(&store, true);
        Self { store, id, did }
    }

    pub(crate) fn trust(&self, other: &Dev) {
        self.trust_as(other, DeviceKind::Terminal);
    }

    /// This device's own row says it is unattended (what enrollment records for a VPS).
    pub(crate) fn make_unattended(&self) {
        self.store
            .with_conn(|c| {
                c.execute(
                    "UPDATE sync_devices SET attendance = 'unattended' WHERE device_id = ?1",
                    [&self.did],
                )?;
                Ok(())
            })
            .unwrap();
    }

    pub(crate) fn trust_as(&self, other: &Dev, kind: DeviceKind) {
        self.trust_with(other, Attendance::Attended, kind);
    }

    pub(crate) fn trust_with(&self, other: &Dev, attendance: Attendance, kind: DeviceKind) {
        self.store
            .sync_register_device(
                &other.id.public(),
                "peer",
                DeviceRole::Holder,
                attendance,
                kind,
                VerifiedBy::Sas,
            )
            .unwrap();
    }

    fn append(&self, n: u8, name: &str) -> Op {
        let fields = HostFields {
            name: Some(name.into()),
            ..Default::default()
        };
        self.store
            .sync_append_local(
                &self.id,
                OpBody::HostUpsert {
                    host_uid: [n; 16],
                    fields,
                },
            )
            .unwrap()
    }

    pub(crate) fn append_host(&self) -> Op {
        self.append(1, "h")
    }

    fn hash(&self) -> [u8; 32] {
        self.store.sync_state_hash().unwrap()
    }

    fn pair(&self, peer: &Dev) -> Option<PairState> {
        load_pair(&self.store, &peer.did).unwrap()
    }
}

pub(crate) fn ring(n: usize) -> Vec<Dev> {
    let devs: Vec<Dev> = (0..n).map(|_| Dev::new()).collect();
    for a in &devs {
        for b in &devs {
            if a.did != b.did {
                a.trust(b);
            }
        }
        // A device records itself when it enrolls into a ring.
        a.store
            .sync_register_device(
                &a.id.public(),
                "self",
                DeviceRole::Holder,
                Attendance::Attended,
                DeviceKind::Terminal,
                VerifiedBy::Sas,
            )
            .unwrap();
    }
    devs
}

type Pair = (Result<RoundSummary>, Result<RoundSummary>);

fn round_with<S>(c: &Dev, peer: &DeviceId, cl: PipeLink, sl: PipeLink, server: S) -> Pair
where
    S: FnOnce(&mut PipeLink) -> Result<RoundSummary> + Send,
{
    let mut cl = cl;
    let mut sl = sl;
    std::thread::scope(|sc| {
        let h = sc.spawn(move || server(&mut sl));
        let r = run_round(&mut cl, &c.store, &c.id, peer);
        drop(cl);
        (r, h.join().unwrap())
    })
}

fn round(c: &Dev, s: &Dev) -> Pair {
    let (cl, sl) = pipe_pair();
    round_with(c, &s.did, cl, sl, |l| run_sync_serve(&s.store, &s.id, l))
}

fn ok(p: Pair) -> (RoundSummary, RoundSummary) {
    (p.0.expect("client"), p.1.expect("server"))
}

/// A server that speaks the real protocol but lets the test rewrite the tails (and heads) it sends.
fn scripted_server(
    link: &mut PipeLink,
    s: &Dev,
    mut heads: impl FnMut(&mut HeadsMsg),
    mut tails: impl FnMut(&DeviceId, Vec<WireOp>) -> Vec<WireOp>,
) -> Result<RoundSummary> {
    let mut sum = RoundSummary::default();
    let mut sess = Session::new(link, false);
    let ctx = handshake(&mut sess, &s.store, &s.id, None, &mut None)?;
    sum.peer = ctx.peer.id.clone();
    let mut mine = heads_msg(&s.store, &s.id)?;
    heads(&mut mine);
    let theirs = match sess.recv()? {
        SyncMsg::Heads(h) => h,
        o => return sess.unexpected("heads", &o),
    };
    sess.send(&SyncMsg::Heads(mine))?;
    absorb_heads(&s.store, &theirs, &mut sum)?;
    loop {
        match sess.recv()? {
            SyncMsg::WantTail {
                device_id,
                after_seq,
            } => {
                let ops = s
                    .store
                    .sync_chain_tail(&device_id, after_seq)?
                    .iter()
                    .map(WireOp::of)
                    .collect();
                let ops = tails(&device_id, ops);
                sess.send(&SyncMsg::Tail { device_id, ops })?;
            }
            SyncMsg::EndWants => break,
            o => return sess.unexpected("want", &o),
        }
    }
    pull(&mut sess, &s.store, &theirs.heads, &mut sum)?;
    absorb_forks(&s.store, &theirs, &mut sum)?;
    finish(&mut sess, &s.store, ctx, &mut sum)?;
    Ok(sum)
}

fn scripted(
    c: &Dev,
    s: &Dev,
    heads: impl FnMut(&mut HeadsMsg) + Send,
    tails: impl FnMut(&DeviceId, Vec<WireOp>) -> Vec<WireOp> + Send,
) -> Pair {
    let (cl, sl) = pipe_pair();
    round_with(c, &s.did, cl, sl, move |l| {
        scripted_server(l, s, heads, tails)
    })
}

fn flaw(devs: &[Dev]) -> Vec<[u8; 32]> {
    devs.iter().map(Dev::hash).collect()
}

#[test]
fn two_stores_converge_and_the_ratchet_advances_every_round() {
    let d = ring(2);
    let (a, b) = (&d[0], &d[1]);
    for i in 0..5 {
        a.append(i, &format!("a{i}"));
        b.append(100 + i, &format!("b{i}"));
    }
    let (c, s) = ok(round(a, b));
    assert_eq!(a.hash(), b.hash());
    assert_eq!(
        (c.applied, c.received, s.applied, s.received),
        (5, 5, 5, 5),
        "{:?} {:?}",
        c.reject_reasons,
        s.reject_reasons
    );
    assert!(c.first_contact && s.first_contact && !c.epoch_advanced);
    assert_eq!(a.pair(b).unwrap().epoch, 0);
    assert_eq!(
        a.pair(b).unwrap().key,
        b.pair(a).unwrap().key,
        "both sides derived the same key"
    );

    a.append(50, "later");
    let (c, s) = ok(round(a, b));
    assert!(!c.first_contact && c.epoch_advanced && s.epoch_advanced);
    assert_eq!(a.hash(), b.hash());
    ok(round(b, a));
    let (pa, pb) = (a.pair(b).unwrap(), b.pair(a).unwrap());
    assert_eq!((pa.epoch, pb.epoch), (2, 2));
    assert_eq!(pa.key, pb.key);
    assert!(
        pb.next.is_none(),
        "the server committed after the acknowledgement"
    );
}

#[test]
fn a_third_device_learns_through_a_relay_and_all_converge() {
    let d = ring(3);
    for (i, x) in d.iter().enumerate() {
        x.append(i as u8 + 1, &format!("h{i}"));
    }
    ok(round(&d[0], &d[1]));
    ok(round(&d[1], &d[2]));
    ok(round(&d[0], &d[1]));
    assert_eq!(flaw(&d)[0], flaw(&d)[1]);
    assert_eq!(flaw(&d)[1], flaw(&d)[2]);
}

#[test]
fn a_long_tail_travels_in_several_frames() {
    let d = ring(2);
    for i in 0..(MAX_OPS_PER_TAIL + 300) {
        d[0].append((i % 200) as u8, &format!("n{i}"));
    }
    let (c, _) = ok(round(&d[1], &d[0]));
    assert_eq!(c.applied, MAX_OPS_PER_TAIL + 300);
    assert_eq!(d[0].hash(), d[1].hash());
}

#[test]
fn reordered_and_duplicated_tails_still_converge() {
    let d = ring(2);
    for i in 0..6 {
        d[0].append(i, &format!("x{i}"));
    }
    let (c, _) = ok(scripted(
        &d[1],
        &d[0],
        |_| {},
        |_, mut ops| {
            ops.reverse();
            let dup = ops.clone();
            ops.extend(dup);
            ops
        },
    ));
    assert_eq!(c.applied, 6, "{c:?}");
    assert_eq!(
        c.duplicates, 6,
        "the second copies are recognised, not applied twice"
    );
    assert_eq!(d[0].hash(), d[1].hash());
}

#[test]
fn malformed_input_is_an_error_and_changes_nothing() {
    type Mangle = Box<dyn Fn(&mut Vec<WireOp>) + Send + Sync>;
    let cases: Vec<(&str, Mangle)> = vec![
        (
            "not json",
            Box::new(|ops| ops[0].canonical = b"{{{{".to_vec()),
        ),
        ("empty", Box::new(|ops| ops[0].canonical.clear())),
        (
            "trailing",
            Box::new(|ops| ops[0].canonical.extend_from_slice(b" ")),
        ),
    ];
    for (name, f) in cases {
        let d = ring(2);
        d[0].append(1, "x");
        let before = d[1].hash();
        let (c, _) = scripted(
            &d[1],
            &d[0],
            |_| {},
            |_, mut ops| {
                f(&mut ops);
                ops
            },
        );
        let e = c.expect_err(name).to_string();
        assert!(e.contains("malformed op"), "{name}: {e}");
        assert_eq!(d[1].hash(), before, "{name}");
        assert!(d[1].pair(&d[0]).is_none(), "{name}: nothing committed");
    }
}

#[test]
fn caps_are_enforced_per_message() {
    let d = ring(2);
    d[0].append(1, "x");
    let (c, _) = scripted(
        &d[1],
        &d[0],
        |_| {},
        |_, ops| std::iter::repeat_n(ops[0].clone(), MAX_OPS_PER_TAIL + 1).collect(),
    );
    assert!(c.unwrap_err().to_string().contains("cap"));

    let d = ring(2);
    let bogus = HeadRef {
        device_id: "0123456789abcdef".into(),
        seq: 1,
        hash: [0; 32],
    };
    let (c, _) = scripted(
        &d[1],
        &d[0],
        |h| h.heads = vec![bogus.clone(); MAX_HEADS + 1],
        |_, o| o,
    );
    assert!(c.unwrap_err().to_string().contains("cap"));

    let d = ring(2);
    d[0].append(1, "x");
    let (c, _) = scripted(
        &d[1],
        &d[0],
        |_| {},
        |dev, ops| {
            if dev.is_empty() {
                ops
            } else {
                ops.into_iter()
                    .chain(std::iter::once(WireOp {
                        canonical: vec![],
                        sig: [0; 64],
                    }))
                    .collect()
            }
        },
    );
    assert!(c.is_err());
}

#[test]
fn garbage_frames_and_wrong_order_end_the_round() {
    let d = ring(2);
    for frame in [
        json!({"t": "nope"}),
        json!([1, 2]),
        json!({"t": "heads"}),
        json!({"t": "finish", "mac": "zz"}),
    ] {
        let (cl, sl) = pipe_pair();
        let f = frame.clone();
        let (c, _) = round_with(&d[0], &d[1].did, cl, sl, move |l| {
            l.send(&f)?;
            Err(anyhow!("sent garbage"))
        });
        let e = c.unwrap_err().to_string();
        assert!(
            e.contains("malformed frame") || e.contains("protocol violation"),
            "{frame}: {e}"
        );
    }

    // A valid message at the wrong point.
    let (cl, sl) = pipe_pair();
    let (c, _) = round_with(&d[0], &d[1].did, cl, sl, |l| {
        l.send(&serde_json::to_value(SyncMsg::EndWants)?)?;
        Err(anyhow!("x"))
    });
    assert!(c.unwrap_err().to_string().contains("protocol violation"));
}

#[test]
fn ops_of_a_device_only_the_peer_knows_wait_for_review_without_harm() {
    let d = ring(2);
    let x = Dev::new();
    d[0].trust(&x);
    x.append(9, "from a device only the server knows");
    d[0].store
        .sync_ingest(x.store.sync_chain_tail(&x.did, 0).unwrap().remove(0))
        .unwrap();
    d[0].append(1, "real");
    let (c, _) = ok(round(&d[1], &d[0]));
    assert_eq!(c.applied, 1);
    assert_eq!(c.pending_arrived, 1);
    let held = d[1].store.sync_pending_with_reasons().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].1, "unknown-author");
    assert!(d[1]
        .store
        .sync_chain_heads()
        .unwrap()
        .iter()
        .all(|(dev, _, _)| *dev != x.did));
}

#[test]
fn a_forged_op_is_counted_as_rejected() {
    let d = ring(2);
    d[0].append(1, "real");
    let (c, _) = ok(scripted(
        &d[1],
        &d[0],
        |_| {},
        |_, ops| {
            ops.into_iter()
                .map(|mut w| {
                    w.sig[0] ^= 1;
                    w
                })
                .collect()
        },
    ));
    assert_eq!((c.applied, c.rejected), (0, 1));
    assert!(d[1].store.sync_chain_heads().unwrap().is_empty());
}

#[test]
fn equivocation_is_proven_between_peers_and_forwarded_to_a_third() {
    let d = ring(4);
    let (a, b, c, e) = (&d[0], &d[1], &d[2], &d[3]);
    a.append(1, "one");
    let honest = a.append(1, "two");
    let mut other = honest.clone();
    other.body = OpBody::HostUpsert {
        host_uid: [1; 16],
        fields: HostFields {
            notes: Some(Some("forked".into())),
            ..Default::default()
        },
    };
    other.signature = a.id.sign(&other.canonical_bytes());
    for dev in [b, c] {
        for op in a
            .store
            .sync_chain_tail(&a.did, 0)
            .unwrap()
            .into_iter()
            .take(1)
        {
            dev.store.sync_ingest(op).unwrap();
        }
    }
    b.store.sync_ingest(honest).unwrap();
    c.store.sync_ingest(other).unwrap();

    let (cs, ss) = ok(round(b, c));
    assert_eq!(cs.forks, vec![a.did.clone()]);
    assert_eq!(ss.forks, vec![a.did.clone()]);

    let (es, _) = ok(round(e, b));
    assert_eq!(
        es.forks,
        vec![a.did.clone()],
        "the proof travels and is checked by the receiver itself"
    );
    let row = e
        .store
        .sync_devices()
        .unwrap()
        .into_iter()
        .find(|r| r.id == a.did)
        .unwrap();
    assert_eq!(row.status, DeviceStatus::Compromised);
    // Compromised devices are not served any more.
    assert!(round(a, e).0.is_err());
}

#[test]
fn version_unknown_peer_and_impersonation_are_refused() {
    let d = ring(2);
    let stranger = Dev::new();

    // A stranger that only the client knows.
    let c = Dev::with(stranger.id.clone());
    c.trust(&d[0]);
    let (cr, sr) = round(&c, &d[0]);
    assert!(sr.unwrap_err().to_string().contains("not enrolled"));
    assert!(cr.is_err());

    // No common version.
    let (cl, sl) = pipe_pair();
    let (cr, sr) = {
        let mut sl = sl;
        let mut cl = cl;
        std::thread::scope(|sc| {
            let h = sc.spawn(|| run_sync_serve(&d[0].store, &d[0].id, &mut sl));
            let mut s = Session::new(&mut cl, true);
            let _ = s.recv();
            let hello = Hello {
                proto: 9,
                min_proto: 9,
                device_id: d[1].did.clone(),
                nonce: [1; 32],
                eph: [2; 32],
                checkpoint: None,
                domain: None,
                team_format: None,
                domain_min_format: None,
            };
            let r = s
                .send(&SyncMsg::Hello(hello))
                .and_then(|_| s.recv().map(|_| ()));
            drop(cl);
            (r, h.join().unwrap())
        })
    };
    assert!(sr
        .unwrap_err()
        .to_string()
        .contains("no common protocol version"));
    assert!(cr.is_err());

    // Claiming another device's id with a different key.
    let (mut cl, mut sl) = pipe_pair();
    let imp = Dev::new();
    let sr = std::thread::scope(|sc| {
        let h = sc.spawn(|| run_sync_serve(&d[0].store, &d[0].id, &mut sl));
        let mut s = Session::new(&mut cl, true);
        let _ = s.recv();
        let hello = Hello {
            proto: 1,
            min_proto: 1,
            device_id: d[1].did.clone(),
            nonce: [1; 32],
            eph: [2; 32],
            checkpoint: None,
            domain: None,
            team_format: None,
            domain_min_format: None,
        };
        let _ = s.send(&SyncMsg::Hello(hello));
        let msg = s.tr.labelled("auth", CLIENT);
        let _ = s.send(&SyncMsg::Auth {
            sig: imp.id.sign(&msg),
        });
        let _ = s.recv();
        drop(cl);
        h.join().unwrap()
    });
    assert!(sr.unwrap_err().to_string().contains("possession"));
}

/// Clone `a`'s pair state with `peer` onto a fresh store with the same identity: a disk copy.
fn disk_clone(a: &Dev, peer: &Dev) -> Dev {
    let c = Dev::with(a.id.clone());
    c.trust(peer);
    save_pair(&c.store, &peer.did, &a.pair(peer).unwrap()).unwrap();
    c
}

#[test]
fn a_clone_that_missed_one_round_is_behind_and_moves_nothing() {
    let d = ring(2);
    let (a, p) = (&d[0], &d[1]);
    ok(round(a, p));
    ok(round(a, p));
    let clone = disk_clone(a, p);
    clone.append(7, "written on the clone");
    ok(round(a, p)); // the original goes on: both are at epoch 3 now, the clone at 1
    let before = p.hash();
    let (cs, ss) = ok(round(&clone, p));
    assert_eq!(cs.behind, vec![p.did.clone()]);
    assert_eq!(ss.behind, vec![a.did.clone()]);
    assert_eq!(
        (cs.sent + cs.received + cs.applied, ss.applied),
        (0, 0),
        "no op moved"
    );
    assert_eq!(p.hash(), before);
    // The original is unaffected.
    let (c, _) = ok(round(a, p));
    assert!(c.epoch_advanced && c.behind.is_empty());
}

#[test]
fn whichever_copy_syncs_first_wins_and_the_other_is_behind() {
    let d = ring(2);
    let (a, p) = (&d[0], &d[1]);
    ok(round(a, p));
    ok(round(a, p));
    let clone = disk_clone(a, p);
    let (c, _) = ok(round(&clone, p));
    assert!(
        c.behind.is_empty() && c.epoch_advanced,
        "the first copy to arrive is accepted"
    );
    let (c, _) = ok(round(a, p));
    assert_eq!(
        c.behind,
        vec![p.did.clone()],
        "the original now looks stale: rehabilitate by enrolling again"
    );
}

#[test]
fn a_lost_acknowledgement_does_not_strand_an_honest_pair() {
    let d = ring(2);
    let (a, p) = (&d[0], &d[1]);
    ok(round(a, p));
    let (cl, sl) = pipe_pair();
    let cl = cl.with_hook(|v| v["t"] != "ack");
    let (cr, sr) = round_with(a, &p.did, cl, sl, |l| run_sync_serve(&p.store, &p.id, l));
    assert!(
        cr.is_ok() && sr.is_err(),
        "the client committed, the server never saw the acknowledgement"
    );
    assert_eq!((a.pair(p).unwrap().epoch, p.pair(a).unwrap().epoch), (1, 0));
    assert!(p.pair(a).unwrap().next.is_some());
    let (c, s) = ok(round(a, p));
    assert!(c.behind.is_empty() && s.behind.is_empty());
    assert_eq!((a.pair(p).unwrap().epoch, p.pair(a).unwrap().epoch), (2, 2));
}

#[test]
fn any_modified_frame_fails_the_round_and_commits_nothing() {
    let ids = [
        Arc::new(DeviceIdentity::generate()),
        Arc::new(DeviceIdentity::generate()),
    ];
    let fresh = || {
        let (a, p) = (Dev::with(ids[0].clone()), Dev::with(ids[1].clone()));
        a.trust(&p);
        p.trust(&a);
        a.append(1, "a");
        p.append(2, "p");
        ok(round(&a, &p));
        a.append(3, "more");
        p.append(4, "more");
        (a, p)
    };
    // Count the frames of an honest second round.
    let (a, p) = fresh();
    let (cl, sl) = pipe_pair();
    let (cn, sn) = (cl.counter(), sl.counter());
    ok(round_with(&a, &p.did, cl, sl, |l| {
        run_sync_serve(&p.store, &p.id, l)
    }));
    let (nc, ns) = (cn.load(Ordering::SeqCst), sn.load(Ordering::SeqCst));
    assert!(nc >= 8 && ns >= 8, "{nc} {ns}");

    for (client_side, n) in [(true, nc), (false, ns)] {
        for k in 0..n {
            if client_side && k == n - 1 {
                continue; // the acknowledgement closes the round; nothing follows it
            }
            let (a, p) = fresh();
            let (before_a, before_p) = (a.pair(&p).unwrap(), p.pair(&a).unwrap());
            let mut i = 0usize;
            let tamper = move |v: &mut Value| {
                if i == k {
                    // Semantically inert (unknown fields are ignored): only the transcript sees it.
                    v["x"] = json!(1);
                }
                i += 1;
                true
            };
            let (mut cl, mut sl) = pipe_pair();
            if client_side {
                cl = cl.with_hook(tamper);
            } else {
                sl = sl.with_hook(tamper);
            }
            let (cr, sr) = round_with(&a, &p.did, cl, sl, |l| run_sync_serve(&p.store, &p.id, l));
            let seen = |r: &Result<RoundSummary>| r.as_ref().map_or(true, |s| !s.behind.is_empty());
            assert!(
                seen(&cr) || seen(&sr),
                "frame {k} from the {} went unnoticed",
                if client_side { "client" } else { "server" }
            );
            // Neither side advanced past what the other can still verify.
            let (aa, pp) = (a.pair(&p).unwrap(), p.pair(&a).unwrap());
            assert!(
                aa.epoch <= before_a.epoch + 1 && pp.epoch == before_p.epoch,
                "frame {k}"
            );
        }
    }
}

// ------------------------------------------------- checkpoints over the wire

fn approve_all(d: &Dev) {
    loop {
        let pending = d.store.sync_pending().unwrap();
        if pending.is_empty() {
            return;
        }
        for op in pending {
            let _ = d.store.sync_resolve_pending(&op.hash(), true);
        }
    }
}

fn converge(devs: &[&Dev]) {
    for _ in 0..2 {
        for a in devs {
            for b in devs {
                if a.did != b.did {
                    ok(round(a, b));
                }
            }
        }
        for d in devs {
            approve_all(d);
        }
    }
}

fn many_ops(devs: &[&Dev], base: u8, n: u8) {
    for (i, d) in devs.iter().enumerate() {
        for k in 0..n {
            d.append(base + (i as u8) * 20 + k, &format!("h{base}-{i}-{k}"));
        }
    }
}

/// `proposer` proposes; the rounds carry the blob, the signs and the
/// acceptance (the driver runs at the end of every round).
fn checkpoint(devs: &[&Dev], proposer: usize, now: i64) -> [u8; 32] {
    converge(devs);
    let p = devs[proposer];
    let (op, _) = p.store.sync_checkpoint_propose(&p.id, None, now).unwrap();
    for _ in 0..3 {
        converge(devs);
    }
    for d in devs {
        let row = d
            .store
            .sync_checkpoints()
            .unwrap()
            .into_iter()
            .find(|c| c.proposal_hash == op.hash())
            .expect("every device learned the proposal");
        assert_eq!(
            row.status,
            crate::sync::oplog::CheckpointStatus::Accepted,
            "{} signers {:?} required {:?}; ops: {:?}",
            d.did,
            row.signers,
            row.required,
            d.store
                .with_conn(|c| {
                    let mut st = c.prepare(
                        "SELECT device_id, kind, state FROM sync_ops WHERE kind LIKE 'Checkpoint%'",
                    )?;
                    let rows = st.query_map([], |r| {
                        Ok(format!(
                            "{} {} {}",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?
                        ))
                    })?;
                    Ok(rows.map(Result::unwrap).collect::<Vec<_>>())
                })
                .unwrap()
        );
    }
    op.hash()
}

/// Ring of `n` devices with two accepted checkpoints and a prune on device 0.
fn pruned_ring(n: usize, now: i64) -> (Vec<Dev>, crate::sync::oplog::PruneReport) {
    let devs = ring(n);
    let refs: Vec<&Dev> = devs.iter().collect();
    many_ops(&refs, 1, 4);
    checkpoint(&refs, 0, now);
    many_ops(&refs, 100, 4);
    checkpoint(&refs, 1, now + 100);
    many_ops(&refs, 150, 2);
    converge(&refs);
    let report = devs[0].store.sync_prune(now + 8 * 86_400 + 1_000).unwrap();
    (devs, report)
}

#[test]
fn a_fresh_store_bootstraps_over_the_wire_from_a_pruned_peer() {
    let now = crate::store::now_ts();
    let (devs, report) = pruned_ring(3, now);
    assert!(report.ops_deleted > 0, "{report:?}");
    let (a, b) = (&devs[0], &devs[1]);
    // The pruned peer cannot serve the old tails any more.
    let first = a.store.sync_chain_tail(&b.did, 0).unwrap_err();
    assert!(first.downcast_ref::<crate::sync::oplog::Pruned>().is_some());

    let f = Dev::new();
    f.trust(a);
    a.trust(&f);
    // A store with no ring does not take a checkpoint from whoever it talks to ...
    let (cl, _) = round(&f, a);
    let e = format!("{:#}", cl.unwrap_err());
    assert!(e.contains("enrollment"), "{e}");
    assert!(f.store.sync_chain_heads().unwrap().is_empty());
    // ... it joins by enrollment: the inviter's resolved state.
    let anchor = a.store.sync_join_anchor_build(&a.id).unwrap();
    f.store
        .sync_join_adopt(
            &anchor,
            &crate::sync::oplog::BootstrapTrust::Enrollment {
                inviter: a.did.clone(),
            },
        )
        .unwrap();
    let (fs, _) = ok(round(&f, a));
    assert!(fs.adopted.is_none(), "{fs:?}");
    // Work after the adoption reaches the newcomer by tail.
    b.append(200, "after");
    converge(&[&devs[0], &devs[1], &devs[2]]);
    for _ in 0..2 {
        ok(round(&f, a));
        approve_all(&f);
    }
    assert_eq!(
        f.hash(),
        b.hash(),
        "same state as a store with the full history"
    );
    assert_eq!(
        f.store.sync_projection_hash().unwrap(),
        b.store.sync_projection_hash().unwrap()
    );
}

#[test]
fn a_peer_behind_past_the_floor_is_told_pruned_and_adopts_the_checkpoint() {
    let now = crate::store::now_ts();
    let (a, b, c) = (Dev::new(), Dev::new(), Dev::new());
    for x in [&a, &b, &c] {
        for y in [&a, &b, &c] {
            if x.did != y.did {
                x.trust(y);
            }
        }
    }
    // c writes once, long ago, and then goes quiet.
    c.store
        .sync_append_local_at(
            &c.id,
            OpBody::HostUpsert {
                host_uid: [90; 16],
                fields: HostFields {
                    name: Some("old".into()),
                    ..Default::default()
                },
            },
            now - 40 * 86_400,
        )
        .unwrap();
    converge(&[&a, &b, &c]);
    let live = [&a, &b];
    many_ops(&live, 1, 4);
    checkpoint(&live, 0, now);
    many_ops(&live, 100, 4);
    checkpoint(&live, 1, now + 100);
    many_ops(&live, 150, 2);
    converge(&live);
    assert!(
        a.store
            .sync_prune(now + 8 * 86_400 + 1_000)
            .unwrap()
            .ops_deleted
            > 0
    );

    let (cs, _) = ok(round(&c, &a));
    assert!(cs.adopted.is_some(), "{cs:?}");
    approve_all(&c);
    ok(round(&c, &a));
    approve_all(&c);
    assert_eq!(c.hash(), a.hash());
}

#[test]
fn a_lying_peers_checkpoint_chunk_fails_verification_and_changes_nothing() {
    let now = crate::store::now_ts();
    let (devs, _) = pruned_ring(3, now);
    let a = &devs[0];
    let f = Dev::new();
    f.trust(a);
    a.trust(&f);
    let (cl, sl) = pipe_pair();
    let mut flipped = false;
    let sl = sl.with_hook(move |v| {
        if v["t"] == "checkpoint_chunk" && !flipped {
            flipped = true;
            let data = v["data"].as_str().unwrap().to_string();
            let mut bytes = data.into_bytes();
            let i = bytes.len() / 2;
            bytes[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
            v["data"] = Value::String(String::from_utf8(bytes).unwrap());
        }
        true
    });
    let pair = round_with(&f, &a.did, cl, sl, |l| run_sync_serve(&a.store, &a.id, l));
    assert!(
        pair.0.is_err(),
        "the client must refuse the altered checkpoint"
    );
    assert!(f.store.sync_chain_heads().unwrap().is_empty());
    assert!(f.store.sync_checkpoints().unwrap().is_empty());
}

#[test]
fn an_offline_device_adopts_a_checkpoint_and_keeps_its_own_unsynced_ops_on_top() {
    let now = crate::store::now_ts();
    let (a, b, c) = (Dev::new(), Dev::new(), Dev::new());
    for x in [&a, &b, &c] {
        for y in [&a, &b, &c] {
            if x.did != y.did {
                x.trust(y);
            }
        }
    }
    c.store
        .sync_append_local_at(
            &c.id,
            OpBody::HostUpsert {
                host_uid: [90; 16],
                fields: HostFields {
                    name: Some("old".into()),
                    ..Default::default()
                },
            },
            now - 40 * 86_400,
        )
        .unwrap();
    converge(&[&a, &b, &c]);
    // c writes three more ops while it is offline.
    let mine: Vec<[u8; 32]> = (0..3)
        .map(|k| c.append(80 + k, &format!("offline{k}")).hash())
        .collect();
    let live = [&a, &b];
    many_ops(&live, 1, 4);
    checkpoint(&live, 0, now);
    many_ops(&live, 100, 4);
    checkpoint(&live, 1, now + 100);
    many_ops(&live, 150, 2);
    converge(&live);
    assert!(
        a.store
            .sync_prune(now + 8 * 86_400 + 1_000)
            .unwrap()
            .ops_deleted
            > 0
    );

    let (cs, _) = ok(round(&c, &a));
    assert!(cs.adopted.is_some(), "{cs:?}");
    // Its own ops are on top of the adopted base, unchanged.
    let tail: Vec<[u8; 32]> = c
        .store
        .sync_chain_tail(&c.did, 1)
        .unwrap()
        .iter()
        .map(|o| o.hash())
        .collect();
    assert_eq!(tail, mine);
    // Everyone ends in the same state as a peer that got them normally.
    for _ in 0..2 {
        for (x, y) in [(&c, &a), (&a, &b), (&b, &a), (&c, &a)] {
            ok(round(x, y));
        }
        for d in [&a, &b, &c] {
            approve_all(d);
        }
    }
    assert_eq!(c.hash(), b.hash());
    assert_eq!(a.hash(), b.hash());
    assert_eq!(
        c.store.sync_projection_hash().unwrap(),
        b.store.sync_projection_hash().unwrap()
    );
}

#[test]
fn an_own_chain_that_diverges_from_the_checkpoint_is_refused_naming_the_seq() {
    let now = crate::store::now_ts();
    let (devs, _) = pruned_ring(3, now);
    let a = &devs[0];
    // Another copy of device 2's key with a different first op: a fork of its own chain.
    let twin = Dev::with(devs[2].id.clone());
    for d in &devs[..2] {
        twin.trust(d);
    }
    let head = a
        .store
        .sync_checkpoint_head()
        .unwrap()
        .expect("a serves a checkpoint");
    let bytes = a.store.sync_checkpoint_bytes(&head).unwrap().unwrap();
    let bundle = crate::sync::oplog::checkpoint::bundle_from_bytes(&bytes).unwrap();
    let OpBody::CheckpointPropose { cut, .. } = &bundle.proposal.body else {
        unreachable!()
    };
    let cut_seq = cut.iter().find(|c| c.device_id == twin.did).unwrap().seq;
    // The twin wrote its own chain up to the cut: other ops, same seqs.
    for k in 0..cut_seq {
        twin.append(70 + (k as u8), &format!("twin{k}"));
    }
    let err = twin
        .store
        .sync_checkpoint_accept(&bytes, &a.did, true)
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("diverges") && msg.contains(&format!("seq {cut_seq}")),
        "{msg}"
    );
    // Nothing changed: the twin's own op is still there.
    assert_eq!(
        twin.store.sync_chain_tail(&twin.did, 0).unwrap().len() as u64,
        cut_seq
    );
}

// ======================================================== review round 1 (protocol)

#[test]
fn rv_headattest_with_a_malformed_device_id_wedges_every_round() {
    let d = ring(3);
    let (a, b, c) = (&d[0], &d[1], &d[2]);
    // The op itself is refused by the static checks (ingest runs the same ones).
    let e = a
        .store
        .sync_append_local(
            &a.id,
            OpBody::HeadAttest {
                device_id: "zz".into(),
                seq: 1,
                chain_hash: [7; 32],
            },
        )
        .unwrap_err();
    assert!(e.to_string().contains("16 lowercase hex"), "{e:#}");
    // A peer's gossip with a bad entry is skipped, the round goes on.
    ok(scripted(
        b,
        a,
        |h| {
            h.gossip.push(WireHead {
                device_id: "zz".into(),
                seq: 1,
                hash: [7; 32],
                sig: [0; 64],
            })
        },
        |_, ops| ops,
    ));
    let (cb, sb) = round(b, c);
    assert!(
        cb.is_ok() && sb.is_ok(),
        "honest b<->c round failed: client {:?} server {:?}",
        cb.err(),
        sb.err()
    );
}

#[test]
fn an_op_derived_head_claim_never_shadows_or_replaces_a_signed_head() {
    let d = ring(2);
    let (a, b) = (&d[0], &d[1]);
    let op = a.append(1, "x");
    b.store
        .sync_append_local(
            &b.id,
            OpBody::HeadAttest {
                device_id: b.did.clone(),
                seq: 1,
                chain_hash: op.hash(),
            },
        )
        .unwrap();
    // The claim is stored unsigned and is not gossiped.
    let gossip = |x: &Dev| -> usize {
        x.store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM sync_head_attests WHERE length(signature) = 64",
                    [],
                    |r| r.get::<_, i64>(0),
                )? as usize)
            })
            .unwrap()
    };
    assert_eq!(gossip(b), 0);
}

#[test]
fn rv_bundle_hex_slice_panics_and_poisons_the_store() {
    let d = ring(2);
    let s = format!("a\u{e9}{}", "a".repeat(125));
    assert_eq!(s.len(), 128);
    let v = json!({"proposal": {"c": "", "s": s}, "signs": [], "heads": [], "state": ""});
    let bytes = serde_json::to_vec(&v).unwrap();
    let store = &d[0].store;
    let peer = d[1].did.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.sync_checkpoint_accept(&bytes, &peer, false)
    }));
    let panicked = r.is_err();
    let usable = store.sync_devices().is_ok();
    assert!(
        !panicked && usable,
        "panicked={panicked} store usable afterwards={usable}"
    );
}

#[test]
fn rv_forged_checkpoint_from_any_peer_replaces_the_state() {
    let now = crate::store::now_ts();
    let atk = ring(2);
    let (m, m2) = (&atk[0], &atk[1]);
    let honest = Dev::new();
    let v = Dev::new();
    v.trust(m);
    v.trust(&honest);
    v.store
        .sync_register_device(
            &v.id.public(),
            "self",
            DeviceRole::Holder,
            Attendance::Attended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )
        .unwrap();
    for s in [m, m2] {
        s.trust(&v);
        s.trust(&honest);
    }
    m.store
        .sync_append_local(
            &m.id,
            OpBody::HostUpsert {
                host_uid: [0xEE; 16],
                fields: HostFields {
                    name: Some("evil".into()),
                    address: Some("evil.example".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    for s in [m, m2] {
        s.store
            .with_conn(|c| {
                c.execute(
                    "UPDATE sync_devices SET status='compromised', fork_a=?2, fork_b=?2 WHERE device_id=?1",
                    rusqlite::params![honest.did, {
                        let mut blob = vec![b'H'];
                        blob.extend_from_slice(&[0u8; 64 + 32]);
                        blob.extend_from_slice(&1u64.to_be_bytes());
                        blob.extend_from_slice(honest.did.as_bytes());
                        blob
                    }],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let refs = [m, m2];
    many_ops(&refs, 1, 4);
    checkpoint(&refs, 0, now);
    many_ops(&refs, 100, 4);
    checkpoint(&refs, 1, now + 100);
    many_ops(&refs, 150, 2);
    converge(&refs);
    m.store.sync_prune(now + 8 * 86_400 + 1_000).unwrap();
    // V has no ring state of its own: a checkpoint from a peer is refused.
    let (vc, _) = round(&v, m);
    assert!(vc.is_err(), "a store with no ring took a peer's checkpoint");
    // A V with a ring of its own refuses it too: m2 and m cannot sign for V's devices.
    let v2 = Dev::new();
    v2.trust(m);
    v2.trust(&honest);
    v2.append(5, "mine");
    let (vc2, _) = round(&v2, m);
    assert!(
        vc2.is_err(),
        "a device with a ring took a forged checkpoint"
    );
    // v never reviewed anything, yet:
    let devs = v.store.sync_devices().unwrap();
    let injected = devs.iter().any(|d| d.id == m2.did);
    let framed = devs
        .iter()
        .find(|d| d.id == honest.did)
        .is_some_and(|d| d.status == DeviceStatus::Compromised);
    let addr: Option<String> = v
        .store
        .with_conn(|c| {
            Ok(
                c.query_row("SELECT address FROM hosts WHERE name='evil'", [], |r| {
                    r.get(0)
                })
                .ok(),
            )
        })
        .unwrap();
    let pending = v.store.sync_pending().unwrap().len();
    assert!(
        !injected && !framed && addr.is_none() && pending == 0,
        "attacker device injected={injected}; honest device marked compromised without proof={framed}; evil host applied={addr:?}; pending={pending}"
    );
}

#[test]
fn rv_future_dated_checkpoint_makes_every_honest_op_wait_as_stale() {
    use crate::sync::oplog::checkpoint::{latest_accepted_hash, required_for};
    let d = ring(3);
    let (a, b, c) = (&d[0], &d[1], &d[2]);
    let refs: Vec<&Dev> = d.iter().collect();
    let now = crate::store::now_ts();
    many_ops(&refs, 1, 2);
    converge(&refs);
    // The proposer picks its own timestamp: a month ahead (our own store would refuse to
    // propose it, so the op is written by hand).
    let ts = now + 31 * 86_400;
    let (cut, state, hash) = a.store.sync_checkpoint_build(None, ts).unwrap();
    let (required, prev) = a
        .store
        .with_conn(|c| Ok((required_for(c, &cut, ts)?, latest_accepted_hash(c)?)))
        .unwrap();
    let op = a
        .store
        .sync_append_local_at(
            &a.id,
            OpBody::CheckpointPropose {
                state_len: state.len() as u64,
                cut,
                state_hash: hash,
                prev_checkpoint: prev,
                required,
            },
            ts,
        )
        .unwrap();
    for _ in 0..3 {
        converge(&refs);
    }
    // No honest device signs or records it.
    let verdict = b.store.sync_checkpoint_verify(&op, &state).unwrap();
    assert!(
        matches!(verdict, crate::sync::oplog::CheckpointVerdict::Blocked(_)),
        "{verdict:?}"
    );
    let bundle = crate::sync::oplog::CheckpointBundle {
        proposal: op.clone(),
        signs: vec![],
        heads: vec![],
        state: state.clone(),
    };
    assert!(b.store.sync_checkpoint_record(&bundle).is_err());
    let accepted = b
        .store
        .sync_checkpoints()
        .unwrap()
        .into_iter()
        .any(|c| c.status == crate::sync::oplog::CheckpointStatus::Accepted);
    b.append(77, "after");
    ok(round(b, c));
    let reasons = c.store.sync_pending_with_reasons().unwrap();
    let stale = reasons.iter().filter(|(_, r)| r == "stale").count();
    assert!(
        !accepted && stale == 0,
        "accepted at b={accepted}; {stale} plain Green ops of an honest device wait as 'stale' on c"
    );
}

#[test]
fn rv_an_offline_rival_wins_a_name_and_renames_the_real_host() {
    let d = ring(2);
    let (a, b) = (&d[0], &d[1]);
    for n in 0..10u8 {
        b.append(50 + n, &format!("x{n}"));
    }
    b.store
        .sync_append_local(
            &b.id,
            OpBody::HostUpsert {
                host_uid: [1; 16],
                fields: HostFields {
                    name: Some("prod".into()),
                    address: Some("p.example".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    // a, offline: its own host, then a Safe rename.
    a.store
        .sync_append_local(
            &a.id,
            OpBody::HostUpsert {
                host_uid: [2; 16],
                fields: HostFields {
                    name: Some("test".into()),
                    address: Some("q.example".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    a.store
        .sync_append_local(
            &a.id,
            OpBody::HostUpsert {
                host_uid: [2; 16],
                fields: HostFields {
                    name: Some("prod".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    ok(round(a, b));
    // b's user approves what is shown as a new host, and sees the rename as its own item.
    let held = b.store.sync_pending_with_reasons().unwrap();
    let rename = held
        .iter()
        .find(|(o, _)| matches!(&o.body, OpBody::HostUpsert { host_uid, fields } if *host_uid == [2; 16] && fields.name.as_deref() == Some("prod")))
        .expect("the rename onto a taken name waits for review");
    assert_eq!(rename.1, "tier");
    for (op, _) in &held {
        if op.hash() != rename.0.hash() {
            b.store.sync_resolve_pending(&op.hash(), true).unwrap();
        }
    }
    let by_name: Option<String> = b
        .store
        .with_conn(|c| {
            Ok(
                c.query_row("SELECT address FROM hosts WHERE name='prod'", [], |r| {
                    r.get(0)
                })
                .ok(),
            )
        })
        .unwrap();
    assert_eq!(
        by_name.as_deref(),
        Some("p.example"),
        "the name prod now resolves to the other host"
    );
}

#[test]
fn rv_unbounded_green_op_is_refused_before_it_is_stored_or_relayed() {
    let d = ring(2);
    let a = &d[0];
    let e = a
        .store
        .sync_append_local(
            &a.id,
            OpBody::ShareStorageKey {
                epoch: 1,
                sealed: vec![7u8; 400_000],
            },
        )
        .unwrap_err();
    assert!(e.to_string().contains("sealed key is over"), "{e:#}");
    assert_eq!(a.store.sync_log_growth(0).unwrap().0, 0);
}

#[test]
fn rv_the_largest_accepted_op_fits_a_tail_frame() {
    use crate::sync::oplog::MAX_OP_BYTES;
    let d = ring(2);
    let a = &d[0];
    // The biggest op the store takes, built by hand (the body caps keep honest ops far below).
    let mut op = a
        .store
        .sync_append_local(
            &a.id,
            OpBody::HeadAttest {
                device_id: a.did.clone(),
                seq: 1,
                chain_hash: [1; 32],
            },
        )
        .unwrap();
    op.body = OpBody::ShareStorageKey {
        epoch: 1,
        sealed: vec![7u8; 1],
    };
    let fill = MAX_OP_BYTES - op.canonical_bytes().len();
    op.body = OpBody::ShareStorageKey {
        epoch: 1,
        sealed: vec![7u8; 1 + fill / 2],
    };
    // JSON hex-escapes nothing, but the exact byte count is not the point: stay below the limit.
    while op.canonical_bytes().len() > MAX_OP_BYTES {
        if let OpBody::ShareStorageKey { sealed, .. } = &mut op.body {
            sealed.pop();
        }
    }
    let frame = serde_json::to_value(&SyncMsg::Tail {
        device_id: a.did.clone(),
        ops: vec![WireOp::of(&op)],
    })
    .unwrap();
    let r = crate::sync::transport::write_frame(&mut Vec::new(), &frame);
    assert!(
        r.is_ok(),
        "an op of {} bytes does not fit a frame: {:?}",
        op.canonical_bytes().len(),
        r.err()
    );
}

// ============================================================ P7: a large log (measurement)

/// A device on a file-backed database (fsync per commit, like a real profile).
fn file_dev(dir: &std::path::Path, name: &str) -> Dev {
    let id = Arc::new(DeviceIdentity::generate());
    let did = id.public().device_id();
    let store = Arc::new(LauncherStore::open(dir.join(format!("{name}.db"))).unwrap());
    crate::sync::ceremony::test_force(&store, true);
    Dev { store, id, did }
}

#[test]
#[ignore = "measurement: run by hand with --ignored --nocapture"]
fn p7_measure_a_round_over_a_large_log() {
    use std::time::Instant;
    let n: usize = std::env::var("P7_OPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4500);
    let dir = tempfile::tempdir().unwrap();
    let a = file_dev(dir.path(), "a");
    let b = file_dev(dir.path(), "b");
    for (x, y) in [(&a, &b), (&b, &a)] {
        x.trust(y);
        x.store
            .sync_register_device(
                &x.id.public(),
                "self",
                DeviceRole::Holder,
                Attendance::Attended,
                DeviceKind::Terminal,
                VerifiedBy::Sas,
            )
            .unwrap();
    }
    let t = Instant::now();
    for i in 0..n {
        let mut uid = [0u8; 16];
        uid[..8].copy_from_slice(&(i as u64).to_be_bytes());
        a.store
            .sync_append_local(
                &a.id,
                OpBody::CredUpdate {
                    host_uid: uid,
                    ciphertext: vec![9; 1000],
                    wrapped_shares: vec![crate::sync::oplog::WrappedShare {
                        recipient: b.did.clone(),
                        alg: crate::sync::crypto::ALG_CURRENT,
                        sealed: vec![1; 900],
                    }],
                },
            )
            .unwrap();
    }
    eprintln!("P7 append {n} ops on a: {:?}", t.elapsed());
    let (bytes, _) = (a.store.sync_log_growth(0).unwrap().1, 0);
    eprintln!("P7 log bytes: {bytes}");

    let t = Instant::now();
    let (cl, sv) = round(&b, &a);
    eprintln!(
        "P7 first round b<-a: {:?} client {:?} server {:?}",
        t.elapsed(),
        cl.as_ref()
            .map(|s| (s.applied, s.pending_arrived, s.received, s.rejected))
            .map_err(|e| e.to_string()),
        sv.map(|s| s.sent).map_err(|e| e.to_string())
    );
    eprintln!("P7 b pending {}", b.store.sync_pending().unwrap().len());

    let t = Instant::now();
    let anchor = a.store.sync_join_anchor_build(&a.id);
    eprintln!(
        "P7 join anchor build: {:?} -> {:?}",
        t.elapsed(),
        anchor
            .as_ref()
            .map(|x| x.state.len())
            .map_err(|e| e.to_string())
    );

    let now = crate::store::now_ts();
    let t = Instant::now();
    let proposed = a.store.sync_checkpoint_propose(&a.id, None, now);
    eprintln!(
        "P7 a proposes: {:?} {:?}",
        t.elapsed(),
        proposed.as_ref().map(|_| ()).map_err(|e| e.to_string())
    );
    let t = Instant::now();
    let r = round(&b, &a);
    eprintln!(
        "P7 round with the proposal: {:?} client ok={}",
        t.elapsed(),
        r.0.is_ok()
    );
    let rows = |x: &Dev| -> Vec<String> {
        x.store
            .sync_checkpoints()
            .unwrap()
            .iter()
            .map(|c| {
                format!(
                    "{:?} signers={}/{}",
                    c.status,
                    c.signers.len(),
                    c.required.len()
                )
            })
            .collect()
    };
    eprintln!("P7 checkpoints a {:?} b {:?}", rows(&a), rows(&b));
    let verdict = proposed.as_ref().ok().map(|(op, st)| {
        b.store
            .sync_checkpoint_verify(op, st)
            .map_err(|e| e.to_string())
    });
    eprintln!("P7 b verifies the proposal while its pending ops wait: {verdict:?}");
    let t = Instant::now();
    approve_all(&b);
    eprintln!("P7 b approves all {n}: {:?}", t.elapsed());
    for k in 0..3 {
        let t = Instant::now();
        let _ = round(&b, &a);
        let _ = round(&a, &b);
        eprintln!(
            "P7 settle round {k}: {:?}; a {:?} b {:?}",
            t.elapsed(),
            rows(&a),
            rows(&b)
        );
    }
}

#[test]
#[ignore = "measurement: run by hand with --ignored --nocapture"]
fn p7_scaling_mem() {
    p7_scaling(true, 600, false);
}

#[test]
#[ignore = "measurement: run by hand with --ignored --nocapture"]
fn p7_scaling_file_one_commit_per_op() {
    p7_scaling(false, 300, false);
}

#[test]
#[ignore = "measurement: run by hand with --ignored --nocapture"]
fn p7_scaling_file_batched() {
    p7_scaling(false, 300, true);
}

fn p7_scaling(mem: bool, n: usize, batched: bool) {
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = if mem {
        (Dev::new(), Dev::new())
    } else {
        (file_dev(dir.path(), "a"), file_dev(dir.path(), "b"))
    };
    for (x, y) in [(&a, &b), (&b, &a)] {
        x.trust(y);
        x.store
            .sync_register_device(
                &x.id.public(),
                "self",
                DeviceRole::Holder,
                Attendance::Attended,
                DeviceKind::Terminal,
                VerifiedBy::Sas,
            )
            .unwrap();
    }
    let mut ops = Vec::new();
    let mut t = Instant::now();
    for i in 0..n {
        let mut uid = [0u8; 16];
        uid[..8].copy_from_slice(&(i as u64).to_be_bytes());
        ops.push(
            a.store
                .sync_append_local(
                    &a.id,
                    OpBody::CredUpdate {
                        host_uid: uid,
                        ciphertext: vec![9; 1000],
                        wrapped_shares: vec![crate::sync::oplog::WrappedShare {
                            recipient: b.did.clone(),
                            alg: crate::sync::crypto::ALG_CURRENT,
                            sealed: vec![1; 900],
                        }],
                    },
                )
                .unwrap(),
        );
        if (i + 1) % 100 == 0 {
            eprintln!(
                "P7S mem={mem} append ops {}..{}: {:?} per 100",
                i - 99,
                i + 1,
                t.elapsed()
            );
            t = Instant::now();
        }
    }
    t = Instant::now();
    if batched {
        for (k, chunk) in ops.chunks(100).enumerate() {
            b.store.sync_ingest_batch(chunk.to_vec()).unwrap();
            eprintln!(
                "P7S mem={mem} batched ingest chunk {k}: {:?} per 100",
                t.elapsed()
            );
            t = Instant::now();
        }
        return;
    }
    for (i, op) in ops.into_iter().enumerate() {
        b.store.sync_ingest(op).unwrap();
        if (i + 1) % 100 == 0 {
            eprintln!(
                "P7S mem={mem} ingest ops {}..{}: {:?} per 100",
                i - 99,
                i + 1,
                t.elapsed()
            );
            t = Instant::now();
        }
    }
}

// ======================================================== review round 3 (protocol)

#[test]
fn rv3_two_unpromoted_mirrors_sign_for_a_device_that_was_away() {
    let now = crate::store::now_ts();
    let atk = ring(2);
    let (m, m2) = (&atk[0], &atk[1]);
    let honest = Dev::new();
    let v = Dev::new();
    v.store
        .sync_register_device(
            &v.id.public(),
            "self",
            DeviceRole::Holder,
            Attendance::Attended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )
        .unwrap();
    // The honest holder was last heard of long ago, so V does not count it as live.
    v.trust(&honest);
    // The compromised peer m is a holder; the sybil m2 is only an attended MIRROR in V's table.
    v.trust(m);
    v.store
        .sync_register_device(
            &m2.id.public(),
            "sybil",
            DeviceRole::Mirror,
            Attendance::Attended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )
        .unwrap();
    m.trust(&v);
    m2.trust(&v);
    v.store
        .sync_append_local_at(
            &v.id,
            OpBody::HostUpsert {
                host_uid: [0x77; 16],
                fields: HostFields {
                    name: Some("mine".into()),
                    ..Default::default()
                },
            },
            now - 40 * 86_400,
        )
        .unwrap();
    m.append(0x10, "m-early");
    ok(round(&v, m));
    m.store
        .sync_append_local(
            &m.id,
            OpBody::HostUpsert {
                host_uid: [0xEE; 16],
                fields: HostFields {
                    name: Some("evil".into()),
                    address: Some("evil.example".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let refs = [m, m2];
    many_ops(&refs, 1, 4);
    checkpoint(&refs, 0, now);
    many_ops(&refs, 100, 4);
    checkpoint(&refs, 1, now + 100);
    many_ops(&refs, 150, 2);
    converge(&refs);
    assert!(
        m.store
            .sync_prune(now + 8 * 86_400 + 1_000)
            .unwrap()
            .ops_deleted
            > 0
    );
    let (c, _) = round(&v, m);
    let adopted = c.as_ref().map(|s| s.adopted.is_some()).unwrap_or(false);
    let evil: Option<String> = v
        .store
        .with_conn(|c| {
            Ok(
                c.query_row("SELECT address FROM hosts WHERE name='evil'", [], |r| {
                    r.get(0)
                })
                .ok(),
            )
        })
        .unwrap();
    assert!(
        !adopted && evil.is_none(),
        "adopted={adopted}; evil host applied without review={evil:?}"
    );
}

/// Team Hub F0: the three new `Hello` fields are skipped when absent, so a personal Hello (which the
/// auth transcript absorbs) is byte-identical to the one built at 238183c; a team Hello adds them after
/// `checkpoint`, and a Hello from an older build (no such keys) still parses.
#[test]
fn hello_personal_json_unchanged() {
    let mut h = Hello {
        proto: 1,
        min_proto: 1,
        device_id: "0011223344556677".into(),
        nonce: [1; 32],
        eph: [2; 32],
        checkpoint: None,
        domain: None,
        team_format: None,
        domain_min_format: None,
    };
    let golden = format!(
        "{{\"proto\":1,\"min_proto\":1,\"device_id\":\"0011223344556677\",\"nonce\":\"{}\",\"eph\":\"{}\",\"checkpoint\":null}}",
        "01".repeat(32),
        "02".repeat(32)
    );
    assert_eq!(serde_json::to_string(&h).unwrap(), golden);
    let frame = serde_json::to_value(SyncMsg::Hello(h.clone())).unwrap();
    let o = frame.as_object().unwrap();
    assert!(
        !o.contains_key("domain")
            && !o.contains_key("team_format")
            && !o.contains_key("domain_min_format")
    );
    assert_eq!(serde_json::from_str::<Hello>(&golden).unwrap(), h);

    h.domain = Some("aabbccddeeff0011".into());
    h.team_format = Some(1);
    h.domain_min_format = Some(1);
    let team = serde_json::to_string(&h).unwrap();
    assert!(team.ends_with(
        ",\"checkpoint\":null,\"domain\":\"aabbccddeeff0011\",\"team_format\":1,\"domain_min_format\":1}"
    ));
    assert_eq!(serde_json::from_str::<Hello>(&team).unwrap(), h);
}

/// Plan 3.15 item 3: `TeamSeen.formats` is skipped when empty and round-trips when set.
#[test]
fn team_seen_formats_skipped_when_empty() {
    let empty = SyncMsg::TeamSeen {
        records: vec![],
        formats: vec![],
    };
    assert_eq!(
        serde_json::to_string(&empty).unwrap(),
        "{\"t\":\"team_seen\",\"records\":[]}"
    );
    let full = SyncMsg::TeamSeen {
        records: vec![],
        formats: vec![DeviceFormat {
            device: "0011223344556677".into(),
            format: 1,
            at: 5,
        }],
    };
    let s = serde_json::to_string(&full).unwrap();
    assert!(s.ends_with("\"formats\":[{\"device\":\"0011223344556677\",\"format\":1,\"at\":5}]}"));
    assert_eq!(serde_json::from_str::<SyncMsg>(&s).unwrap(), full);
    assert_eq!(
        serde_json::from_str::<SyncMsg>("{\"t\":\"team_seen\",\"records\":[]}").unwrap(),
        empty
    );
}

// ---------------------------------------------------------------- team rounds (P2)

use std::cell::Cell;
use std::sync::Mutex;

thread_local! {
    /// Calls of `ring_epilogue` on this thread: a team round must not make one.
    pub(crate) static EPILOGUES: Cell<usize> = const { Cell::new(0) };
}

const TEAM: DomainId = DomainId([0x42; 8]);

fn team_dev_ring() -> Vec<Dev> {
    let d = ring(2);
    for x in &d {
        set_domain(x, TEAM);
    }
    d
}

fn set_domain(d: &Dev, dom: DomainId) {
    d.store
        .with_conn(|c| {
            crate::team::migrate_team::migrate_team(c)?;
            for (k, v) in [("domain", dom.hex()), ("domain_kind", "share".into())] {
                c.execute(
                    "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
                    rusqlite::params![k, v.as_bytes()],
                )?;
            }
            Ok(())
        })
        .unwrap();
}

#[derive(Default)]
struct Sink {
    offer: Vec<WireSeen>,
    formats: Vec<DeviceFormat>,
    accepted: Mutex<Vec<(DeviceId, usize)>>,
    spoke: Mutex<Vec<(DeviceId, u16)>>,
}

impl SeenSink for Sink {
    fn offer(&self) -> Vec<WireSeen> {
        self.offer.clone()
    }
    fn accept(&self, from: &DeviceId, records: Vec<WireSeen>) {
        self.accepted
            .lock()
            .unwrap()
            .push((from.clone(), records.len()));
    }
    fn formats(&self, _asker: &DeviceId) -> Vec<DeviceFormat> {
        self.formats.clone()
    }
    fn record_format(&self, device: &DeviceId, format: u16) {
        self.spoke.lock().unwrap().push((device.clone(), format));
    }
}

fn seen_rec(d: &Dev) -> WireSeen {
    WireSeen {
        device: d.did.clone(),
        counter: 1,
        ts: 5,
        heads: vec![],
        sig: [7; 64],
    }
}

fn rd<'a>(id: DomainId, fmt: u16, min: u16, seen: Option<&'a dyn SeenSink>) -> RoundDomain<'a> {
    RoundDomain {
        id,
        kind: DomainKind::Share,
        team_format: fmt,
        min_format: min,
        seen,
        accept_revoked_peer: None,
    }
}

/// One team round over a pipe pair. The server's domain is built on its thread (a sink need not be `Sync`).
fn team_round(
    c: &Dev,
    cdom: &RoundDomain<'_>,
    s: &Dev,
    sdom: impl FnOnce() -> RoundDomain<'static> + Send,
) -> Pair {
    let (mut cl, mut sl) = pipe_pair();
    std::thread::scope(|sc| {
        let h = sc.spawn(move || {
            let d = sdom();
            run_sync_serve_in(&s.store, &s.id, &mut sl, &d)
        });
        let r = run_round_in(&mut cl, &c.store, &c.id, &s.did, cdom);
        drop(cl);
        (r, h.join().unwrap())
    })
}

fn team_err(r: &Result<RoundSummary>) -> Option<TeamRoundError> {
    r.as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<TeamRoundError>().copied())
}

#[test]
fn round_team_hello_missing_domain_refused() {
    let d = team_dev_ring();
    // A personal client against a team server.
    let (cl, mut sl) = pipe_pair();
    let (c, s) = (&d[0], &d[1]);
    let (cr, sr) = {
        let mut cl = cl;
        std::thread::scope(|sc| {
            let h = sc.spawn(|| run_sync_serve_in(&s.store, &s.id, &mut sl, &rd(TEAM, 1, 1, None)));
            let r = run_round(&mut cl, &c.store, &c.id, &s.did);
            drop(cl);
            (r, h.join().unwrap())
        })
    };
    assert_eq!(team_err(&sr), Some(TeamRoundError::NoDomain), "{sr:?}");
    assert!(cr.is_err());
    // A team client against a personal server: refused as a mismatch, and nothing moved.
    let (mut cl, mut sl) = pipe_pair();
    let (cr, sr) = std::thread::scope(|sc| {
        let h = sc.spawn(|| run_sync_serve(&s.store, &s.id, &mut sl));
        let r = run_round_in(&mut cl, &c.store, &c.id, &s.did, &rd(TEAM, 1, 1, None));
        drop(cl);
        (r, h.join().unwrap())
    });
    assert_eq!(
        team_err(&sr),
        Some(TeamRoundError::DomainMismatch),
        "{sr:?}"
    );
    assert!(cr.is_err());
}

#[test]
fn round_team_domain_swap_breaks_auth() {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let (cl, mut sl) = pipe_pair();
    // The wire rewrites the domain of the client's Hello.
    let mut cl = cl.with_hook(|v| {
        if v["t"] == "hello" {
            v["domain"] = json!(DomainId([9; 8]).hex());
        }
        true
    });
    let (cr, sr) = std::thread::scope(|sc| {
        let h = sc.spawn(|| run_sync_serve_in(&s.store, &s.id, &mut sl, &rd(TEAM, 1, 1, None)));
        let r = run_round_in(&mut cl, &c.store, &c.id, &s.did, &rd(TEAM, 1, 1, None));
        drop(cl);
        (r, h.join().unwrap())
    });
    assert_eq!(
        team_err(&sr),
        Some(TeamRoundError::DomainMismatch),
        "{sr:?}"
    );
    assert!(cr.is_err());
    // The same rewrite on a database of another domain than the round names is refused before any frame.
    let other = Dev::new();
    set_domain(&other, DomainId([9; 8]));
    let (mut cl, _sl) = pipe_pair();
    let r = run_round_in(
        &mut cl,
        &other.store,
        &other.id,
        &s.did,
        &rd(TEAM, 1, 1, None),
    );
    assert_eq!(team_err(&r), Some(TeamRoundError::DomainMismatch));
}

#[test]
fn round_format_below_min_refused_after_auth() {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let sink = Sink::default();
    let (mut cl, mut sl) = pipe_pair();
    let sent = sl.counter();
    let (cr, sr) = std::thread::scope(|sc| {
        let h =
            sc.spawn(|| run_sync_serve_in(&s.store, &s.id, &mut sl, &rd(TEAM, 2, 2, Some(&sink))));
        let r = run_round_in(&mut cl, &c.store, &c.id, &s.did, &rd(TEAM, 1, 1, None));
        drop(cl);
        (r, h.join().unwrap())
    });
    assert_eq!(
        team_err(&sr),
        Some(TeamRoundError::FormatTooOld { min: 2 }),
        "{sr:?}"
    );
    assert_eq!(
        team_err(&cr),
        Some(TeamRoundError::FormatTooOld { min: 2 }),
        "{cr:?}"
    );
    // Hello, Auth, then the Bye: the refusal came after Auth, and the Hub learned the format spoken.
    assert_eq!(sent.load(Ordering::SeqCst), 3);
    assert_eq!(*sink.spoke.lock().unwrap(), vec![(c.did.clone(), 1)]);
    // At the minimum the same pair works.
    let (cr, sr) = team_round(c, &rd(TEAM, 2, 1, None), s, || rd(TEAM, 2, 2, None));
    ok((cr, sr));
}

fn every_frame() -> Vec<(SyncMsg, bool)> {
    use crate::sync::enroll::{Confirm, EnrollHello, Reveal};
    let dev = || "0011223344556677".to_string();
    vec![
        (
            SyncMsg::Hello(Hello {
                proto: 1,
                min_proto: 1,
                device_id: dev(),
                nonce: [0; 32],
                eph: [0; 32],
                checkpoint: None,
                domain: None,
                team_format: None,
                domain_min_format: None,
            }),
            true,
        ),
        (SyncMsg::Auth { sig: [0; 64] }, true),
        (
            SyncMsg::Prove {
                epoch: None,
                mac: [0; 32],
            },
            true,
        ),
        (SyncMsg::Heads(HeadsMsg::default()), true),
        (
            SyncMsg::WantTail {
                device_id: dev(),
                after_seq: 0,
            },
            true,
        ),
        (
            SyncMsg::Tail {
                device_id: dev(),
                ops: vec![],
            },
            true,
        ),
        (
            SyncMsg::Pruned {
                device_id: dev(),
                floor_seq: 1,
            },
            false,
        ),
        (
            SyncMsg::WantCheckpoint {
                hash: [0; 32],
                offset: 0,
            },
            false,
        ),
        (
            SyncMsg::CheckpointChunk {
                hash: [0; 32],
                offset: 0,
                total: 0,
                data: vec![],
            },
            false,
        ),
        (
            SyncMsg::ShareRequest {
                host_uid: [0; 16],
                request_id: 1,
                eph: [0; 32],
                epoch: 1,
            },
            false,
        ),
        (
            SyncMsg::ShareGranted {
                request_id: 1,
                sealed: vec![],
            },
            false,
        ),
        (
            SyncMsg::ShareDeferred {
                request_id: 1,
                reason: "r".into(),
            },
            false,
        ),
        (SyncMsg::EndWants, true),
        (SyncMsg::Finish { mac: [0; 32] }, true),
        (SyncMsg::Ack { mac: [0; 32] }, true),
        (
            SyncMsg::EnrollHello(EnrollHello {
                ring: None,
                screen: false,
            }),
            false,
        ),
        (SyncMsg::EnrollCommit { commit: [0; 32] }, false),
        (
            SyncMsg::EnrollReveal(Reveal {
                ed25519_pub: [0; 32],
                x25519_pub: [0; 32],
                mlkem_pub: vec![],
                eph: [0; 32],
                nonce: [0; 32],
                name: "n".into(),
                attended: false,
            }),
            false,
        ),
        (
            SyncMsg::EnrollConfirm(Confirm {
                ok: true,
                screen: false,
                sig: [0; 64],
            }),
            false,
        ),
        (
            SyncMsg::EnrollAnchor {
                offset: 0,
                total: 0,
                data: vec![],
            },
            false,
        ),
        (SyncMsg::EnrollAnchorDone { hash: [0; 32] }, false),
        (SyncMsg::Bye { reason: "x".into() }, true),
        (
            SyncMsg::TeamSeen {
                records: vec![],
                formats: vec![],
            },
            true,
        ),
    ]
}

#[test]
fn round_team_frames_allow_list_is_exhaustive() {
    let frames = every_frame();
    let names: std::collections::BTreeSet<_> = frames.iter().map(|(m, _)| m.name()).collect();
    assert_eq!(frames.len(), 23);
    assert_eq!(names.len(), 23, "one sample per SyncMsg variant");
    for (m, want) in &frames {
        assert_eq!(team_frame_allowed(m), *want, "{}", m.name());
    }
    // On the wire: a refused frame in a team round ends it with NotAllowed.
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let (mut cl, mut sl) = pipe_pair();
    let dom = rd(TEAM, 1, 1, None);
    let sr = std::thread::scope(|sc| {
        let h = sc.spawn(|| run_sync_serve_in(&s.store, &s.id, &mut sl, &rd(TEAM, 1, 1, None)));
        let mut sess = Session::new(&mut cl, true).in_domain(Some(&dom));
        let _ = handshake(&mut sess, &c.store, &c.id, Some(&s.did), &mut None);
        let _ = sess.send(&SyncMsg::WantCheckpoint {
            hash: [1; 32],
            offset: 0,
        });
        drop(sess);
        drop(cl);
        h.join().unwrap()
    });
    assert_eq!(team_err(&sr), Some(TeamRoundError::NotAllowed), "{sr:?}");
}

#[test]
fn round_team_skips_screen_and_driver() {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let before = EPILOGUES.with(Cell::get);
    let (cr, sr) = team_round(c, &rd(TEAM, 1, 1, None), s, || rd(TEAM, 1, 1, None));
    ok((cr, sr));
    assert_eq!(
        EPILOGUES.with(Cell::get),
        before,
        "a team round never runs the ring epilogue"
    );
    // The personal round does, once.
    let p = ring(2);
    ok(round(&p[0], &p[1]));
    assert_eq!(EPILOGUES.with(Cell::get), before + 1);
}

fn set_status(on: &Dev, of: &Dev, status: &str) {
    on.store
        .with_conn(|c| {
            c.execute(
                "UPDATE sync_devices SET status = ?2 WHERE device_id = ?1",
                rusqlite::params![of.did, status],
            )?;
            Ok(())
        })
        .unwrap();
}

/// A team round where one side holds the other's row with `status`; `pick` names the exception on that side.
/// `server_judges`: the Hub (server) holds the client's row as `status` instead of the client holding the server's.
fn round_vs_status(
    status: &str,
    server_judges: bool,
    pick: impl FnOnce(&Dev) -> Option<DeviceId>,
) -> Result<RoundSummary> {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let mut cdom = rd(TEAM, 1, 1, None);
    if server_judges {
        set_status(s, c, status);
        let accept = pick(c);
        let r = team_round(c, &cdom, s, move || {
            let mut sd = rd(TEAM, 1, 1, None);
            sd.accept_revoked_peer = accept;
            sd
        });
        r.1
    } else {
        set_status(c, s, status);
        cdom.accept_revoked_peer = pick(s);
        team_round(c, &cdom, s, || rd(TEAM, 1, 1, None)).0
    }
}

#[test]
fn round_team_accept_revoked_peer_only_for_the_named_revoked_peer() {
    let other = Dev::new().did;
    for server in [false, true] {
        let side = if server { "server" } else { "client" };
        assert!(
            round_vs_status("revoked", server, |_| None).is_err(),
            "{side}: no exception"
        );
        assert!(
            round_vs_status("revoked", server, |p| Some(p.did.clone())).is_ok(),
            "{side}: the named revoked peer passes"
        );
        assert!(
            round_vs_status("revoked", server, |_| Some(other.clone())).is_err(),
            "{side}: another id named"
        );
        assert!(
            round_vs_status("compromised", server, |p| Some(p.did.clone())).is_err(),
            "{side}: a compromised peer never passes"
        );
    }
}

#[test]
fn round_team_no_pair_state() {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    s.append_host();
    for _ in 0..2 {
        let (cs, ss) = ok(team_round(c, &rd(TEAM, 1, 1, None), s, || {
            rd(TEAM, 1, 1, None)
        }));
        assert!(!cs.epoch_advanced && !ss.epoch_advanced);
        assert!(
            c.pair(s).is_none() && s.pair(c).is_none(),
            "no sync_pair row in a team DB"
        );
        // The Hub's heads reach the client for the rollback warning.
        assert!(
            cs.peer_heads
                .iter()
                .any(|(dev, seq, _)| *dev == s.did && *seq == 1),
            "{:?}",
            cs.peer_heads
        );
    }
    // The Hub DB is replaced (restore): the same identity on a fresh database; the member needs no action.
    let fresh = Dev::with(s.id.clone());
    fresh.trust(c);
    fresh
        .store
        .sync_register_device(
            &s.id.public(),
            "self",
            DeviceRole::Holder,
            Attendance::Attended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )
        .unwrap();
    set_domain(&fresh, TEAM);
    ok(team_round(c, &rd(TEAM, 1, 1, None), &fresh, || {
        rd(TEAM, 1, 1, None)
    }));
    assert!(c.pair(&fresh).is_none() && fresh.pair(c).is_none());
}

#[test]
fn round_team_seen_records_and_formats_flow_to_the_right_side() {
    let d = team_dev_ring();
    let (c, s) = (&d[0], &d[1]);
    let csink = Sink {
        offer: vec![seen_rec(c)],
        ..Default::default()
    };
    let fmt = DeviceFormat {
        device: c.did.clone(),
        format: 1,
        at: 9,
    };
    let ssink = Sink {
        offer: vec![seen_rec(s), seen_rec(s)],
        formats: vec![fmt.clone()],
        ..Default::default()
    };
    let (cr, sr) = {
        let (mut cl, mut sl) = pipe_pair();
        std::thread::scope(|sc| {
            let h = sc.spawn(|| {
                run_sync_serve_in(&s.store, &s.id, &mut sl, &rd(TEAM, 1, 1, Some(&ssink)))
            });
            let r = run_round_in(
                &mut cl,
                &c.store,
                &c.id,
                &s.did,
                &rd(TEAM, 1, 1, Some(&csink)),
            );
            drop(cl);
            (r, h.join().unwrap())
        })
    };
    let (cs, _ss) = ok((cr, sr));
    assert_eq!(*ssink.accepted.lock().unwrap(), vec![(c.did.clone(), 1)]);
    assert_eq!(*csink.accepted.lock().unwrap(), vec![(s.did.clone(), 2)]);
    assert_eq!(cs.formats, vec![fmt], "the Hub's formats reach the client");
    // Without a sink both sides still exchange one empty TeamSeen and the formats stay empty.
    let (cs, _) = ok(team_round(c, &rd(TEAM, 1, 1, None), s, || {
        rd(TEAM, 1, 1, None)
    }));
    assert!(cs.formats.is_empty());
}
