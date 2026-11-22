//! The member side of the Hub (plan H3): rounds, rollback warning, status inputs, receipts,
//! the Hub move, the background thread. The Hub side of every round is the real
//! `run_sync_serve_in` over an in-process pipe, on its own profile and its own copies of the
//! domain databases.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use serde_json::Value;
use sshub_sync_proto::team::{
    ids, Approver, CredsMode, Dev, DomainId, GrantRef, HistoryMode, HubRef, Preset, Role,
    ShareMember, TeamId, TeamOp, TEAM_FORMAT,
};

use crate::app::tests::MemoryPasswordStore;
use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::client::TransportError;
use crate::sync::crypto::{Argon2Profile, DeviceIdentity};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{DeviceId, HostFields, Op, OpBody};
use crate::sync::protocol::{
    run_sync_serve_in, RoundDomain, RoundSummary, SeenHeadRef, SeenSink, SyncLink, WireSeen,
};
use crate::sync::transport::{Conn, Limits};
use crate::team::client::{self, Heads, Hubward, PinMove, Target, TeamRoundReport};
use crate::team::roster::{self, RemoveOpts};
use crate::team::status::Verdict;
use crate::team::{domain, seen};

const FAST: Argon2Profile = Argon2Profile {
    mem_kib: 64,
    iters: 1,
};

// ---- fixtures --------------------------------------------------------------------------------

struct Node {
    _dir: tempfile::TempDir,
    paths: ProfilePaths,
    secrets: MemoryPasswordStore,
    id: DeviceIdentity,
}

impl Node {
    fn new() -> Node {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        Node {
            paths: ProfilePaths {
                data_root: root.clone(),
                id: "p1".into(),
                name: "test".into(),
                root: root.clone(),
                config_file: root.join("config.toml"),
                ssh_config: root.join("ssh_config"),
                compat: false,
            },
            _dir: dir,
            secrets: MemoryPasswordStore::default(),
            id: DeviceIdentity::generate(),
        }
    }

    fn hub() -> Node {
        let mut n = Node::new();
        n.id = domain::hub_identity(&n.paths, &n.secrets).unwrap();
        n
    }

    /// Put this node's key where `domain::identity` finds it for `team`.
    fn install(&self, team: &TeamId) {
        let dir = domain::team_dir(&self.paths, team);
        std::fs::create_dir_all(&dir).unwrap();
        let blob = self.id.to_encrypted_with("pw", FAST, &[1; 16], &[2; 24]);
        std::fs::write(dir.join("device.key"), blob).unwrap();
        self.secrets
            .set(&format!("team-key:{}", team.hex()), "pw")
            .unwrap();
    }

    fn dev(&self) -> DeviceId {
        self.id.public().device_id()
    }

    fn roster(&self, team: &TeamId) -> LauncherStore {
        domain::open(&self.paths, team, team, DomainKind::Roster).unwrap()
    }
}

/// A consistent copy of a domain database (the file alone would miss the WAL).
fn copy_db(src: &LauncherStore, dest: &Path) {
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", dest.display()));
    }
    let dest = dest.to_str().unwrap().to_string();
    src.with_conn(|c| {
        c.execute("VACUUM INTO ?1", [&dest])?;
        Ok(())
    })
    .unwrap();
    std::fs::set_permissions(&dest, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
}

fn db_path(node: &Node, team: &TeamId, d: &DomainId, kind: DomainKind) -> PathBuf {
    let dir = domain::team_dir(&node.paths, team);
    match kind {
        DomainKind::Roster => dir.join("roster.db"),
        _ => dir.join(format!("share-{}.db", d.hex())),
    }
}

struct World {
    team: TeamId,
    owner: Node,
    hub: Node,
    genesis: [u8; 32],
}

impl World {
    fn basis(&self) -> GrantRef {
        GrantRef {
            op: self.genesis,
            device: self.owner.dev(),
        }
    }

    /// Give `to` the owner's current state: the roster and, for the Hub, every space.
    fn sync_copy(&self, to: &Node, spaces: bool) {
        to.install(&self.team);
        for (d, kind) in domain::list(&self.owner.paths, &self.team).unwrap() {
            if kind == DomainKind::Roster || spaces {
                let src = domain::open(&self.owner.paths, &self.team, &d, kind).unwrap();
                copy_db(&src, &db_path(to, &self.team, &d, kind));
            }
        }
    }

    /// A new member: an invite and the `MemberAdd` the owner signs for it.
    fn add_member(&self, name: &str, role: Role, n: u8) -> (Node, DomainId) {
        let node = Node::new();
        let store = self.owner.roster(&self.team);
        let public = node.id.public();
        let invite = DomainId([n; 8]);
        let member = ids::member_id(&self.team, &public.ed25519_pub);
        roster::append(
            &store,
            &self.owner.id,
            OpBody::Team(TeamOp::InviteCreate {
                invite,
                approver: Approver::Any,
                role,
                spaces: vec![],
                for_member: None,
                expiry: i64::MAX / 2,
                ssh_pub: public.ed25519_pub,
                label: name.into(),
                basis: self.basis(),
            }),
        )
        .unwrap();
        roster::append(
            &store,
            &self.owner.id,
            OpBody::Team(TeamOp::MemberAdd {
                member,
                device: public,
                name: name.into(),
                role,
                invite: Some(invite),
                spaces: vec![],
                basis: self.basis(),
            }),
        )
        .unwrap();
        (node, member)
    }

    fn add_space(&self, name: &str) -> DomainId {
        roster::space_create(
            &self.owner.paths,
            &self.owner.secrets,
            &self.team,
            name,
            CredsMode::None,
        )
        .unwrap()
    }

    /// The owner removes `member`; returns the hash of the cut op.
    fn remove(&self, member: &DomainId) -> [u8; 32] {
        let report = roster::remove_member(
            &self.owner.paths,
            &self.owner.secrets,
            &self.team,
            member,
            RemoveOpts {
                confirmed_stale: true,
            },
        )
        .unwrap();
        report
            .ops
            .iter()
            .find(|o| matches!(o.body, OpBody::Team(TeamOp::MemberRemove { .. })))
            .expect("the removal appends a MemberRemove")
            .hash()
    }
}

fn world(min_format: u16) -> World {
    let hub = Node::hub();
    let owner = Node::new();
    let public = owner.id.public();
    let nonce = [3u8; 16];
    let team = ids::team_id(&public.ed25519_pub, &nonce);
    owner.install(&team);
    let store = owner.roster(&team);
    let genesis = roster::append(
        &store,
        &owner.id,
        OpBody::Team(TeamOp::TeamCreate {
            team,
            nonce,
            name: "acme".into(),
            preset: Preset::Solo,
            k: 1,
            min_format,
            owner: Dev {
                member: ids::member_id(&team, &public.ed25519_pub),
                device: public,
                name: "owner".into(),
            },
            relay: hub.id.public(),
            hub: HubRef {
                address: "hub.test:2222".into(),
                ssh_fp: [7; 32],
                generation: 1,
                prev: None,
            },
        }),
    )
    .unwrap()
    .hash();
    World {
        team,
        owner,
        hub,
        genesis,
    }
}

fn add_host(store: &LauncherStore, id: &DeviceIdentity, name: &str) -> Op {
    let me = id.public().device_id();
    store
        .sync_append_local_with(id, |seq| {
            Ok(OpBody::HostUpsert {
                host_uid: ids::creator_uid(&me, seq).map_err(|e| anyhow!(e))?,
                fields: HostFields {
                    name: Some(name.into()),
                    address: Some("10.0.0.1".into()),
                    ..Default::default()
                },
            })
        })
        .unwrap()
}

/// Roomy limits for the claim door: its restore path stores and renders under a loaded test run.
fn claim_limits() -> Limits {
    Limits {
        hello: Duration::from_secs(60),
        idle: Duration::from_secs(60),
        round: Duration::from_secs(180),
    }
}

fn limits() -> Limits {
    Limits {
        hello: Duration::from_secs(3),
        idle: Duration::from_secs(10),
        round: Duration::from_secs(60),
    }
}

/// The Hub's end of the pipe, recording the type of every frame the member sends.
struct Rec<'a> {
    inner: Conn,
    frames: &'a Mutex<Vec<String>>,
}

impl Rec<'_> {
    fn note(&self, v: &Value) {
        let t = v.get("t").and_then(Value::as_str).unwrap_or("?");
        self.frames.lock().unwrap().push(t.to_string());
    }
}

impl SyncLink for Rec<'_> {
    fn send(&mut self, v: &Value) -> anyhow::Result<()> {
        SyncLink::send(&mut self.inner, v)
    }
    fn recv(&mut self) -> anyhow::Result<Value> {
        let v = SyncLink::recv(&mut self.inner)?;
        self.note(&v);
        Ok(v)
    }
    fn recv_first(&mut self) -> anyhow::Result<Value> {
        let v = SyncLink::recv_first(&mut self.inner)?;
        self.note(&v);
        Ok(v)
    }
}

/// A Hub on its own profile, serving real rounds in-process.
struct LocalHub {
    paths: ProfilePaths,
    id: DeviceIdentity,
    team: TeamId,
    min_format: u16,
    offline: AtomicBool,
    /// The asker's key line is a goodbye line (the device was cut): every dial ends silently with status 0.
    goodbye_door: AtomicBool,
    dials: Mutex<Vec<DomainId>>,
    targets: Mutex<Vec<String>>,
    frames: Mutex<Vec<String>>,
    pins: Mutex<Vec<(String, [u8; 32])>>,
    /// The device a roster-door dial comes from (the key line the real Hub would serve).
    asker: Mutex<String>,
}

impl LocalHub {
    fn of(w: &World) -> LocalHub {
        w.sync_copy(&w.hub, true);
        Self::at(w, &w.hub)
    }

    /// A Hub on `node`'s profile with whatever that profile holds (nothing, for a Hub not yet claimed).
    fn at(w: &World, node: &Node) -> LocalHub {
        LocalHub {
            paths: node.paths.clone(),
            id: domain::hub_identity(&node.paths, &node.secrets).unwrap(),
            team: w.team,
            min_format: TEAM_FORMAT,
            offline: AtomicBool::new(false),
            goodbye_door: AtomicBool::new(false),
            dials: Mutex::new(vec![]),
            targets: Mutex::new(vec![]),
            frames: Mutex::new(vec![]),
            pins: Mutex::new(vec![]),
            asker: Mutex::new(String::new()),
        }
    }

    fn dials(&self) -> Vec<DomainId> {
        self.dials.lock().unwrap().clone()
    }

    fn store(&self, d: &DomainId) -> LauncherStore {
        let kind = if *d == self.team {
            DomainKind::Roster
        } else {
            DomainKind::Share
        };
        domain::open(&self.paths, &self.team, d, kind).unwrap()
    }
}

impl Hubward for LocalHub {
    fn dial(
        &self,
        target: &Target,
        d: &DomainId,
        f: &mut dyn FnMut(&mut Conn) -> anyhow::Result<RoundSummary>,
    ) -> Result<RoundSummary, crate::team::agent::DialError> {
        self.dials.lock().unwrap().push(*d);
        self.targets.lock().unwrap().push(target.addr.clone());
        if self.offline.load(Ordering::SeqCst) {
            return Err(TransportError::Offline("hub is down".into()).into());
        }
        if self.goodbye_door.load(Ordering::SeqCst) {
            // The cut device's key line runs the goodbye command: it prints a text and ssh exits 0 with
            // no hello. The reason text deliberately says nothing about an exit code.
            return Err(crate::team::agent::DialError {
                error: TransportError::Offline("the peer closed the connection".into()),
                exited_clean_without_hello: true,
            });
        }
        let kind = if *d == self.team {
            DomainKind::Roster
        } else {
            DomainKind::Share
        };
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let ctl = a.try_clone().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            let server = s.spawn(|| {
                let mut link = Rec {
                    inner: Conn::new(b.try_clone().unwrap(), b, limits(), cancel.clone()),
                    frames: &self.frames,
                };
                // A named asker is served through the real Hub entry (admission, the spaces the roster
                // names, the seeds); without one the round is served straight from the copied databases.
                let asker = self.asker.lock().unwrap().clone();
                if !asker.is_empty() {
                    let _ =
                        crate::team::hub::serve_domain(&self.paths, &self.id, &asker, d, &mut link);
                    return;
                }
                let store = self.store(d);
                let sink = seen::hub_sink(&store, *d);
                let dom = RoundDomain {
                    id: *d,
                    kind,
                    team_format: TEAM_FORMAT,
                    min_format: self.min_format,
                    seen: Some(&sink),
                    accept_revoked_peer: None,
                };
                let _ = run_sync_serve_in(&store, &self.id, &mut link, &dom);
            });
            let mut conn = Conn::new(a.try_clone().unwrap(), a, limits(), cancel.clone());
            let result = f(&mut conn);
            let hello = conn.hello_seen();
            drop(conn);
            let _ = ctl.shutdown(std::net::Shutdown::Both);
            let _ = server.join();
            result.map_err(|e| {
                let reason = format!("{e:#}");
                if hello {
                    TransportError::Failed(reason)
                } else {
                    TransportError::Offline(reason)
                }
                .into()
            })
        })
    }

    fn fetch_roster(
        &self,
        _target: &Target,
        team: &TeamId,
        f: &mut dyn FnMut(&mut Conn) -> anyhow::Result<()>,
    ) -> Result<(), TransportError> {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let ctl = a.try_clone().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let asker = self.asker.lock().unwrap().clone();
        std::thread::scope(|s| {
            let server = s.spawn(|| {
                let mut conn = Conn::new(b.try_clone().unwrap(), b, limits(), cancel.clone());
                let _ = crate::team::hub::serve_roster(&self.paths, &asker, team, &mut conn);
            });
            let mut conn = Conn::new(a.try_clone().unwrap(), a, limits(), cancel.clone());
            let result = f(&mut conn);
            drop(conn);
            let _ = ctl.shutdown(std::net::Shutdown::Both);
            let _ = server.join();
            result.map_err(|e| TransportError::Failed(format!("{e:#}")))
        })
    }

    fn pin(&self, addr: &str, fp: &[u8; 32], _known_hosts: &Path) -> anyhow::Result<()> {
        self.pins.lock().unwrap().push((addr.to_string(), *fp));
        Ok(())
    }

    fn claim_push(
        &self,
        _paths: &ProfilePaths,
        _team: &TeamId,
        _claim: &crate::team::bootstrap::ClaimString,
        _build: &mut dyn FnMut() -> anyhow::Result<Vec<crate::sync::wire::SignedOpBytes>>,
    ) -> anyhow::Result<()> {
        Err(anyhow!("no claim door in this fixture"))
    }

    fn goodbye(&self, _target: &Target) -> anyhow::Result<String> {
        // The Hub's rendered stub for the asking device, as `team-goodbye --device` prints it.
        let asker = self.asker.lock().unwrap().clone();
        let path = crate::team::goodbye::stub_path(&self.paths, &asker)?;
        std::fs::read_to_string(&path).map_err(|e| anyhow!("no goodbye stub: {e}"))
    }
}

fn round(w: &World, node: &Node, hub: &LocalHub, now: i64) -> TeamRoundReport {
    client::round_over(&node.paths, &w.team, &node.id, now, hub).unwrap()
}

fn now() -> i64 {
    crate::store::now_ts()
}

// ---- rounds ----------------------------------------------------------------------------------

#[test]
fn client_one_round_per_space() {
    let w = world(1);
    let s1 = w.add_space("main");
    let s2 = w.add_space("ops");
    let hub = LocalHub::of(&w);

    let t = now();
    let r = round(&w, &w.owner, &hub, t);
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    assert!(r.hub_reachable && r.update_needed.is_none() && r.rollback.is_none());
    assert_eq!(r.per_space.len(), 2);
    assert!(r.per_space.iter().all(|(_, res)| res.is_ok()));
    let dials = hub.dials();
    assert_eq!(dials.len(), 3, "one round per domain: {dials:?}");
    assert_eq!(dials[0], w.team, "the roster goes first");
    let mut spaces = dials[1..].to_vec();
    spaces.sort();
    let mut want = vec![s1, s2];
    want.sort();
    assert_eq!(spaces, want);

    // The outcome is on disk.
    let last = client::last_round(&w.owner.paths, &w.team)
        .unwrap()
        .unwrap();
    assert_eq!((last.at, last.ok, last.hub_reachable), (t, true, true));
    assert_eq!(last.update_needed, None);

    // A second round is three more, never more.
    round(&w, &w.owner, &hub, t + 5);
    assert_eq!(hub.dials().len(), 6);
}

#[test]
fn client_refuses_below_min_format_before_wantatail() {
    // The Hub asks for a newer build than this one: the round ends before the member asks for
    // any tail, the spaces are not even dialled, and the verdict says what to do.
    let w = world(1);
    w.add_space("main");
    let mut hub = LocalHub::of(&w);
    hub.min_format = TEAM_FORMAT + 1;
    let r = round(&w, &w.owner, &hub, now());
    assert_eq!(r.update_needed, Some(TEAM_FORMAT + 1));
    assert!(r.roster.as_ref().unwrap_err().contains("update needed"));
    assert!(r.per_space.iter().all(|(_, res)| res.is_err()));
    assert_eq!(hub.dials().len(), 1, "no space round after a refusal");
    let frames = hub.frames.lock().unwrap().clone();
    assert!(!frames.is_empty(), "the member did speak: {frames:?}");
    assert!(
        !frames.iter().any(|f| f == "want_tail" || f == "tail"),
        "no tail was asked for or sent: {frames:?}"
    );
    let last = client::last_round(&w.owner.paths, &w.team)
        .unwrap()
        .unwrap();
    assert_eq!(last.update_needed, Some(TEAM_FORMAT + 1));

    // The team's own policy above this build: nothing is dialled at all.
    let w = world(TEAM_FORMAT + 2);
    let hub = LocalHub::of(&w);
    let r = round(&w, &w.owner, &hub, now());
    assert_eq!(r.update_needed, Some(TEAM_FORMAT + 2));
    assert!(hub.dials().is_empty());
}

// ---- seen records and receipts ---------------------------------------------------------------

#[test]
fn seen_record_counter_rules() {
    let w = world(1);
    let share = w.add_space("main");
    let store = domain::open(&w.owner.paths, &w.team, &share, DomainKind::Share).unwrap();
    let id = &w.owner.id;
    let me = w.owner.dev();
    let pubkey = id.public().ed25519_pub;
    let t = 1_800_000_000;
    let h = 3600;
    add_host(&store, id, "a");

    let offer = |at: i64| seen::client_sink(&store, id, share, at).offer();

    // One signed record of our own, counter from 1, verifying under the domain and our key.
    let first = offer(t);
    assert_eq!(first.len(), 1);
    let r0: &WireSeen = &first[0];
    assert_eq!((r0.device.as_str(), r0.ts), (me.as_str(), t));
    assert!(r0.counter >= 1);
    assert!(seen::verify_record(&share, &pubkey, r0));
    let mut forged = r0.clone();
    forged.counter += 1;
    assert!(
        !seen::verify_record(&share, &pubkey, &forged),
        "the counter is signed"
    );
    assert!(
        !seen::verify_record(&DomainId([9; 8]), &pubkey, r0),
        "and so is the domain"
    );
    assert!(
        r0.heads.iter().any(|hd| hd.device == me),
        "it names our own chain"
    );

    // Nothing changed and little time passed: no second record. Heads changed but inside six
    // hours: still none.
    assert!(offer(t + h).is_empty());
    add_host(&store, id, "b");
    assert!(offer(t + 2 * h).is_empty(), "at most once per six hours");

    // Past six hours with new heads: one record, the next counter, naming the new head.
    let second = offer(t + 6 * h + 1);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].counter, r0.counter + 1);
    let newest = store
        .sync_chain_heads()
        .unwrap()
        .into_iter()
        .find(|(d, ..)| *d == me)
        .unwrap();
    let named = second[0].heads.iter().find(|hd| hd.device == me).unwrap();
    assert_eq!(named.seq, newest.1);
    assert_eq!(named.prefix, hex::encode(&newest.2[..8]));

    // Unchanged heads again: nothing, however much time passes after the first six hours.
    assert!(offer(t + 13 * h).is_empty());

    // After a restore the Hub still holds a newer record of ours; the counter goes above it.
    let heads: Vec<SeenHeadRef> = vec![SeenHeadRef {
        device: me.clone(),
        seq: 1,
        prefix: hex::encode([0u8; 8]),
    }];
    let hubs = seen::sign_record(id, &share, 50, t + 14 * h, &heads);
    seen::client_sink(&store, id, share, t + 14 * h).accept(&"0".repeat(16), vec![hubs]);
    add_host(&store, id, "c");
    let third = offer(t + 20 * h);
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].counter, 51);
}

/// Owner O, members A (reports), B (removed) and C (away: never rounds again).
struct Removal {
    w: World,
    hub: LocalHub,
    a: Node,
    b: Node,
    c: Node,
    cut: [u8; 32],
}

fn removal() -> Removal {
    let w = world(1);
    let (a, _) = w.add_member("a", Role::Writer, 11);
    let (b, b_member) = w.add_member("b", Role::Writer, 12);
    let (c, _) = w.add_member("c", Role::Writer, 13);
    // C joined before the removal and is away since: it holds the roster as it was.
    w.sync_copy(&c, false);
    let cut = w.remove(&b_member);
    w.sync_copy(&a, false);
    w.sync_copy(&b, false);
    let hub = LocalHub::of(&w);
    Removal {
        w,
        hub,
        a,
        b,
        c,
        cut,
    }
}

fn missing(r: &Removal) -> (u32, u32, Vec<DeviceId>) {
    let receipts = seen::receipts(&r.w.owner.roster(&r.w.team), &r.cut).unwrap();
    (
        receipts.reported,
        receipts.total,
        receipts.missing.into_iter().map(|(d, ..)| d).collect(),
    )
}

#[test]
fn receipts_count_containment_through_void_ops() {
    let r = removal();
    let t = now();
    // The remover's round puts the cut on the Hub; nobody has reported it yet.
    round(&r.w, &r.w.owner, &r.hub, t);
    let (reported0, total0, missing0) = missing(&r);
    assert!(
        missing0.contains(&r.a.dev()) && missing0.contains(&r.c.dev()),
        "{missing0:?}"
    );

    // A holds the cut and reports it through its own round; the remover hears it on his next.
    let ra = round(&r.w, &r.a, &r.hub, t + 10);
    assert!(ra.roster.is_ok(), "{:?}", ra.roster);
    round(&r.w, &r.w.owner, &r.hub, t + 20);
    let (reported1, total1, missing1) = missing(&r);
    assert!(!missing1.contains(&r.a.dev()), "A reported: {missing1:?}");
    assert!(missing1.contains(&r.c.dev()), "C is still away");
    assert_eq!(reported1, reported0 + 1);
    assert_eq!(total1, total0);
}

#[test]
fn nothing_refuses_because_someone_is_away() {
    let r = removal();
    let t = now();
    // C never shows up and B is cut; the owner's rounds still complete, repeatedly, and the
    // verdict stays plain.
    for i in 0..3 {
        let rep = round(&r.w, &r.w.owner, &r.hub, t + i * 10);
        assert!(rep.roster.is_ok(), "{:?}", rep.roster);
        assert!(rep.hub_reachable && rep.update_needed.is_none());
    }
    let (_, _, away) = missing(&r);
    assert!(
        away.contains(&r.c.dev()),
        "C is counted as missing, not as a reason to stop"
    );
    let inputs = client::status_inputs_for(&r.w.owner.paths, &r.w.team, &r.w.owner.dev()).unwrap();
    assert!(matches!(inputs.verdict, Verdict::UpToDate));
    assert!(inputs.rollback.is_none() && inputs.since.is_none());
    // And the member who is away can still round when it returns.
    let rc = round(&r.w, &r.c, &r.hub, t + 100);
    assert!(rc.roster.is_ok(), "{:?}", rc.roster);
}

// ---- status inputs ---------------------------------------------------------------------------

#[test]
fn status_inputs_four_verdict_states() {
    let r = removal();
    let t = now();
    let o = &r.w.owner;
    let inputs = || client::status_inputs_for(&o.paths, &r.w.team, &o.dev()).unwrap();

    // Before any round there is nothing to complain about.
    assert!(matches!(inputs().verdict, Verdict::UpToDate));

    // 1. up to date after a good round.
    round(&r.w, o, &r.hub, t);
    assert!(matches!(inputs().verdict, Verdict::UpToDate));

    // 2. hub unreachable, since the FIRST failed round, not the latest.
    r.hub.offline.store(true, Ordering::SeqCst);
    let rep = round(&r.w, o, &r.hub, t + 100);
    assert!(!rep.hub_reachable && rep.roster.is_err());
    round(&r.w, o, &r.hub, t + 200);
    let i = inputs();
    assert!(matches!(i.verdict, Verdict::HubUnreachable));
    assert_eq!(i.since, Some(t + 100));
    let last = client::last_round(&o.paths, &r.w.team).unwrap().unwrap();
    assert_eq!(
        (last.hub_reachable, last.ok, last.at),
        (false, false, t + 200)
    );

    // Back online: up to date, and the run of failures is forgotten.
    r.hub.offline.store(false, Ordering::SeqCst);
    round(&r.w, o, &r.hub, t + 300);
    let i = inputs();
    assert!(matches!(i.verdict, Verdict::UpToDate) && i.since.is_none());

    // 3. update needed: the Hub asks for a newer build.
    let mut newer = LocalHub::of(&r.w);
    newer.min_format = TEAM_FORMAT + 1;
    round(&r.w, o, &newer, t + 400);
    let i = inputs();
    assert!(matches!(i.verdict, Verdict::UpdateNeeded));
    assert_eq!(
        client::last_round(&o.paths, &r.w.team)
            .unwrap()
            .unwrap()
            .update_needed,
        Some(TEAM_FORMAT + 1)
    );

    // 4. removed: the roster this device holds has its own cut.
    let b = client::status_inputs_for(&r.b.paths, &r.w.team, &r.b.dev()).unwrap();
    assert!(matches!(b.verdict, Verdict::Removed));
    // A live member holding the same roster is not.
    let a = client::status_inputs_for(&r.a.paths, &r.w.team, &r.a.dev()).unwrap();
    assert!(matches!(a.verdict, Verdict::UpToDate));
}

#[test]
fn verdict_priority_is_removed_then_update_then_unreachable() {
    let stored =
        |reachable: bool, update: Option<u16>, since: Option<i64>, goodbye: Option<&str>| {
            client::Stored {
                last: client::LastRound {
                    at: 50,
                    ok: false,
                    hub_reachable: reachable,
                    update_needed: update,
                },
                unreachable_since: since,
                rollback: None,
                goodbye: goodbye.map(String::from),
            }
        };
    let v = |s: Option<&client::Stored>, removed: bool| client::verdict_of(s, removed);
    assert!(matches!(v(None, false).0, Verdict::UpToDate));
    assert!(matches!(
        v(Some(&stored(true, None, None, None)), false).0,
        Verdict::UpToDate
    ));
    let (verdict, since) = v(Some(&stored(false, None, Some(10), None)), false);
    assert!(matches!(verdict, Verdict::HubUnreachable) && since == Some(10));
    // A run without a recorded start falls back to the last attempt.
    assert_eq!(v(Some(&stored(false, None, None, None)), false).1, Some(50));
    assert!(matches!(
        v(Some(&stored(false, Some(2), None, None)), false).0,
        Verdict::UpdateNeeded
    ));
    assert!(matches!(
        v(Some(&stored(false, Some(2), None, None)), true).0,
        Verdict::Removed
    ));
    // A verified goodbye stub is as good as the cut op itself.
    assert!(matches!(
        v(Some(&stored(false, None, Some(1), Some("stub"))), false).0,
        Verdict::Removed
    ));
}

// ---- rollback warning (plan 3.4b) ------------------------------------------------------------

fn chain_heads(store: &LauncherStore) -> Heads {
    let mut h = store.sync_chain_heads().unwrap();
    h.sort();
    h
}

/// The owner pushed a host, then the Hub came back from an older backup; one round later.
struct Rolled {
    w: World,
    hub: LocalHub,
    share: DomainId,
    report: TeamRoundReport,
    t: i64,
}

fn rolled_back() -> Rolled {
    let w = world(1);
    let share = w.add_space("main");
    let hub = LocalHub::of(&w);
    // The Hub's backup: its copy of the space before any host exists.
    let backup_dir = tempfile::tempdir().unwrap();
    let backup = backup_dir.path().join("share.db");
    copy_db(&hub.store(&share), &backup);

    let store = domain::open(&w.owner.paths, &w.team, &share, DomainKind::Share).unwrap();
    add_host(&store, &w.owner.id, "web");
    let t = now();
    let first = round(&w, &w.owner, &hub, t);
    assert!(first.rollback.is_none(), "a normal round warns of nothing");
    assert!(first.per_space[0].1.as_ref().unwrap().sent >= 1);
    // The member's record is what it held after the round, and the Hub holds the host.
    let mut record = client::read_heads(&store).unwrap();
    record.sort();
    assert_eq!(record, chain_heads(&store));
    let me = w.owner.dev();
    assert!(chain_heads(&hub.store(&share))
        .iter()
        .any(|(d, seq, _)| *d == me && *seq >= 2));

    // The Hub is restored from the older backup.
    let live = db_path(&w.hub, &w.team, &share, DomainKind::Share);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", live.display()));
    }
    std::fs::copy(&backup, &live).unwrap();
    std::fs::set_permissions(&live, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert!(!chain_heads(&hub.store(&share))
        .iter()
        .any(|(d, seq, _)| *d == me && *seq >= 2));

    let report = round(&w, &w.owner, &hub, t + 60);
    Rolled {
        w,
        hub,
        share,
        report,
        t,
    }
}

#[test]
fn rollback_warns_never_stops() {
    let Rolled {
        w,
        hub,
        share,
        report,
        ..
    } = rolled_back();
    // The round completed in full: nothing refused, nothing prompted.
    assert!(report.roster.is_ok(), "{:?}", report.roster);
    let space = &report.per_space[0].1;
    assert!(space.is_ok(), "{space:?}");
    assert!(report.hub_reachable && report.update_needed.is_none());
    // One notice, naming the one domain that went back.
    let notice = report.rollback.expect("the Hub showed older heads");
    assert_eq!(notice.domains, vec![share.hex()]);
    // The member re-sent what the Hub lost, in that same round.
    assert!(space.as_ref().unwrap().sent >= 1);
    let store = domain::open(&w.owner.paths, &w.team, &share, DomainKind::Share).unwrap();
    assert_eq!(chain_heads(&hub.store(&share)), chain_heads(&store));
    // The status line has it too.
    let kept = client::last_rollback(&w.owner.paths, &w.team)
        .unwrap()
        .unwrap();
    assert_eq!(kept.domains, vec![share.hex()]);
}

#[test]
fn rollback_notice_clears_after_repush() {
    let Rolled { w, hub, t, .. } = rolled_back();
    assert!(client::last_rollback(&w.owner.paths, &w.team)
        .unwrap()
        .is_some());
    // The next round finds the Hub whole again: no notice, and the status clears.
    let again = round(&w, &w.owner, &hub, t + 120);
    assert!(
        again.rollback.is_none(),
        "{:?}",
        again.rollback.map(|r| r.domains)
    );
    assert!(client::last_rollback(&w.owner.paths, &w.team)
        .unwrap()
        .is_none());
    let inputs = client::status_inputs_for(&w.owner.paths, &w.team, &w.owner.dev()).unwrap();
    assert!(inputs.rollback.is_none());
}

#[test]
fn rollback_regression_rules() {
    let d = |n: &str| n.repeat(16);
    let record: Heads = vec![
        (d("a"), 5, [1; 32]),
        (d("b"), 3, [2; 32]),
        (d("c"), 7, [3; 32]),
    ];
    // Hub at or ahead of the record, same hash: no regression. A device the Hub lacks, a lower
    // seq, and the same seq with another hash are.
    let hub: Heads = vec![(d("a"), 9, [9; 32]), (d("b"), 2, [2; 32])];
    assert_eq!(client::regressions(&record, &hub), vec![d("b"), d("c")]);
    let hub: Heads = vec![
        (d("a"), 5, [1; 32]),
        (d("b"), 3, [8; 32]),
        (d("c"), 7, [3; 32]),
    ];
    assert_eq!(client::regressions(&record, &hub), vec![d("b")]);
    assert!(client::regressions(&record, &record).is_empty());
    assert!(client::regressions(&Heads::new(), &hub).is_empty());
}

// ---- Hub move --------------------------------------------------------------------------------

fn tip_of(w: &World) -> roster::HubRow {
    roster::hub(&w.owner.roster(&w.team)).unwrap()
}

#[test]
fn hubkey_move_accepted_only_above_the_pinned_generation() {
    let w = world(1);
    let tip = tip_of(&w);
    assert_eq!(tip.generation, 1);
    assert_eq!(client::pin_move(None, &tip), PinMove::Init);
    assert_eq!(client::pin_move(Some(1), &tip), PinMove::Keep);
    // A tip below the pin is a replay of an older Hub: refused, the pin stays.
    let mut older = tip.clone();
    older.generation = 1;
    assert_eq!(client::pin_move(Some(2), &older), PinMove::Refused);

    // The roster moves to generation 2 (a HubKey the owner signs, chained to the first).
    let store = w.owner.roster(&w.team);
    roster::append(
        &store,
        &w.owner.id,
        OpBody::Team(TeamOp::HubKey {
            hub: HubRef {
                address: "hub2.test:2222".into(),
                ssh_fp: [8; 32],
                generation: 2,
                prev: Some(tip.op),
            },
            relay: w.hub.id.public(),
            basis: w.basis(),
        }),
    )
    .unwrap();
    let moved = tip_of(&w);
    assert_eq!(moved.generation, 2);
    assert_eq!(client::pin_move(Some(1), &moved), PinMove::Repin);

    // A round pins the new key before it dials, and dials the new address.
    let hub = LocalHub::of(&w);
    let pin_file = domain::team_dir(&w.owner.paths, &w.team).join("hub_pin.json");
    std::fs::write(
        &pin_file,
        format!(
            r#"{{"generation":1,"address":"hub.test:2222","ssh_fp":"{}"}}"#,
            hex::encode([7u8; 32])
        ),
    )
    .unwrap();
    let r = round(&w, &w.owner, &hub, now());
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    assert_eq!(
        *hub.pins.lock().unwrap(),
        vec![("hub2.test:2222".to_string(), [8u8; 32])]
    );
    assert!(hub
        .targets
        .lock()
        .unwrap()
        .iter()
        .all(|a| a == "hub2.test:2222"));
    let pinned: Value = serde_json::from_slice(&std::fs::read(&pin_file).unwrap()).unwrap();
    assert_eq!(pinned["generation"], 2);

    // A pin ABOVE the tip (a client that already saw a newer Hub) is never moved down.
    std::fs::write(
        &pin_file,
        format!(
            r#"{{"generation":5,"address":"hub5.test:22","ssh_fp":"{}"}}"#,
            hex::encode([5u8; 32])
        ),
    )
    .unwrap();
    let hub = LocalHub::of(&w);
    round(&w, &w.owner, &hub, now());
    assert!(hub.pins.lock().unwrap().is_empty());
    assert!(hub
        .targets
        .lock()
        .unwrap()
        .iter()
        .all(|a| a == "hub5.test:22"));
}

// ---- background and names --------------------------------------------------------------------

#[test]
fn spawn_background_runs_each_team_once_per_pass_and_joins_on_drop() {
    let w = world(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_team = Arc::new(Mutex::new(None));
    let handle = {
        let (calls, seen_team) = (calls.clone(), seen_team.clone());
        client::spawn_with(
            w.owner.paths.clone(),
            Duration::from_millis(40),
            move |_, team, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                *seen_team.lock().unwrap() = Some(*team);
            },
        )
    };
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while calls.load(Ordering::SeqCst) < 2 {
        assert!(std::time::Instant::now() < until, "no second pass");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*seen_team.lock().unwrap(), Some(w.team));
    drop(handle); // joins: nothing runs afterwards
    let after = calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(calls.load(Ordering::SeqCst), after);
}

#[test]
fn resolve_team_by_hex_or_exact_name() {
    let w = world(1);
    let p = &w.owner.paths;
    assert_eq!(client::resolve_team(p, &w.team.hex()).unwrap(), w.team);
    assert_eq!(client::resolve_team(p, "acme").unwrap(), w.team);
    let err = client::resolve_team(p, "nope").unwrap_err();
    assert!(err.to_string().contains("no team is called"), "{err}");
}

#[test]
fn recovery_attach_verifies_chain_from_genesis() {
    let w = world(1);
    // The recovery device is a roster member the Hub knows; its machine has no team directory.
    let (member, _) = w.add_member("recovery", Role::Writer, 9);
    let hub = LocalHub::of(&w);
    *hub.asker.lock().unwrap() = member.dev();
    let rec = Node::new();
    let kh = domain::team_dir(&rec.paths, &w.team).join("known_hosts");
    let attach = |genesis: &[u8; 32]| {
        crate::team::bootstrap::recovery_attach_over(
            &rec.paths,
            &w.team,
            "hub.test:2222",
            &kh,
            genesis,
            &hub,
        )
    };

    // A genesis the Hub's roster does not start from is refused.
    let err = attach(&[9; 32]).unwrap_err();
    assert!(format!("{err:#}").contains("genesis"), "{err:#}");

    // The right one leaves the verified roster behind.
    attach(&w.genesis).unwrap();
    let store = rec.roster(&w.team);
    assert_eq!(
        crate::team::bootstrap::genesis_hash(&store).unwrap(),
        w.genesis
    );
}

#[test]
fn joined_writer_syncs_a_space_with_the_real_join_path() {
    use crate::team::invite::InviteLink;
    use crate::team::join::{self, Received};
    let w = world(1);
    let share = w.add_space("main");
    // the owner publishes a host into the space, the Hub gets the state
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "db");
    }
    let hub = LocalHub::of(&w);

    // an invite for the space, approved by the owner exactly as `team approve` does
    let joiner = Node::new();
    let jpub = joiner.id.public();
    let invite = DomainId([0x21; 8]);
    let store = w.owner.roster(&w.team);
    roster::append(
        &store,
        &w.owner.id,
        OpBody::Team(TeamOp::InviteCreate {
            invite,
            approver: Approver::Any,
            role: Role::Writer,
            spaces: vec![share],
            for_member: None,
            expiry: i64::MAX / 2,
            ssh_pub: [5; 32],
            label: "j".into(),
            basis: w.basis(),
        }),
    )
    .unwrap();
    let row = roster::invite(&store, &invite).unwrap().unwrap();
    let approval =
        crate::team::join::approve_member(&w.owner.paths, &w.owner.id, &w.team, &row, &jpub, "j")
            .unwrap();
    // the admin's own round carries the approval to the Hub
    let t = now();
    *hub.asker.lock().unwrap() = w.owner.dev();
    let r = round(&w, &w.owner, &hub, t);
    assert!(
        r.roster.is_ok() && r.per_space.iter().all(|(_, x)| x.is_ok()),
        "{:?} {:?}",
        r.roster,
        r.per_space
    );

    // the joiner's side of the join: its key, then the verification and the space database
    joiner.install(&w.team);
    let link = InviteLink {
        hub: "hub.test:2222".into(),
        hub_fp: [7; 32],
        hub_device: hub.id.public().device_id(),
        genesis: w.genesis,
        team: w.team,
        approver: Approver::Any,
        invite,
        ssh_seed: [0; 32],
    };
    let got = Received {
        admin: w.owner.id.public(),
        ops: crate::team::bootstrap::to_wire(&approval.ops),
        baseline: approval.spaces,
    };
    join::finish_join(&joiner.paths, &link, &jpub, got).unwrap();

    // the joiner's first round on the space: the Hub is recognised, the host arrives
    *hub.asker.lock().unwrap() = joiner.dev();
    let r = round(&w, &joiner, &hub, t + 5);
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    assert!(
        r.per_space.iter().all(|(_, x)| x.is_ok()),
        "{:?}",
        r.per_space
    );
    let roster = joiner.roster(&w.team);
    let sh = domain::open_share(&joiner.paths, &w.team, &share, &roster).unwrap();
    assert!(sh.list_hosts().unwrap().iter().any(|h| h.name == "db"));

    // A space created after the join, with the joiner granted: the next round pulls it, host included.
    let ops = w.add_space("ops");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &ops, &roster).unwrap();
        add_host(&sh, &w.owner.id, "web");
        let basis = roster::basis_of(&sh, &w.owner.dev()).unwrap();
        roster::append(
            &sh,
            &w.owner.id,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share: ops,
                members: vec![ShareMember {
                    member: ids::member_id(&w.team, &jpub.ed25519_pub),
                    device: jpub.clone(),
                    name: "j".into(),
                    role: Role::Writer,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: [0; 32],
                rotate: None,
                pending_rewrap: vec![],
                history_links: vec![],
                grants: vec![],
                basis,
            }),
        )
        .unwrap();
    }
    *hub.asker.lock().unwrap() = w.owner.dev();
    let r = round(&w, &w.owner, &hub, t + 10);
    assert!(
        r.per_space.iter().all(|(_, x)| x.is_ok()),
        "{:?}",
        r.per_space
    );
    *hub.asker.lock().unwrap() = joiner.dev();
    let r = round(&w, &joiner, &hub, t + 15);
    assert!(
        r.per_space.iter().all(|(_, x)| x.is_ok()),
        "{:?}",
        r.per_space
    );
    assert_eq!(r.per_space.len(), 2, "main and ops");
    let roster = joiner.roster(&w.team);
    let sh = domain::open_share(&joiner.paths, &w.team, &ops, &roster).unwrap();
    assert!(sh.list_hosts().unwrap().iter().any(|h| h.name == "web"));
}

#[test]
fn a_space_the_member_is_not_in_is_neither_synced_nor_left_behind() {
    let w = world(1);
    let main = w.add_space("main");
    let (member, _) = w.add_member("m", Role::Writer, 7);
    let secret = w.add_space("secret"); // the owner only: `m` is no member of its log
    let hub = LocalHub::of(&w);
    w.sync_copy(&member, false); // the roster, no space database
    *hub.asker.lock().unwrap() = member.dev();
    let r = round(&w, &member, &hub, now());
    assert!(r.roster.is_ok());
    // `main` and `secret` both refuse `m` (no ShareMemberAdd): nothing reported, nothing on disk
    assert!(r.per_space.is_empty(), "{:?}", r.per_space);
    let on_disk = domain::list(&member.paths, &w.team).unwrap();
    assert!(
        on_disk.iter().all(|(d, _)| *d != main && *d != secret),
        "{on_disk:?}"
    );
}

#[test]
fn a_cut_device_learns_it_is_removed_from_the_goodbye_door() {
    let w = world(1);
    w.add_space("main");
    let (b, b_member) = w.add_member("b", Role::Writer, 21);
    w.sync_copy(&b, false); // b holds the roster as it was: it does not know it is cut
    w.remove(&b_member);
    let hub = LocalHub::of(&w);
    // the Hub renders its stubs after the roster change, as `serve_domain` does
    let hub_roster = hub.store(&w.team);
    crate::team::goodbye::render_all(&hub.paths, &hub_roster, now()).unwrap();
    *hub.asker.lock().unwrap() = b.dev();
    hub.goodbye_door.store(true, Ordering::SeqCst);

    // before the round b has no reason to think it is removed
    let before = client::status_inputs_for(&b.paths, &w.team, &b.dev()).unwrap();
    assert!(matches!(before.verdict, Verdict::UpToDate));

    let r = round(&w, &b, &hub, now());
    assert!(!r.hub_reachable && r.roster.is_err());
    let after = client::status_inputs_for(&b.paths, &w.team, &b.dev()).unwrap();
    assert!(
        matches!(after.verdict, Verdict::Removed),
        "the stub is verified against the roster b holds"
    );
    assert!(after
        .goodbye
        .as_deref()
        .is_some_and(|s| s.starts_with("sshub-goodbye v1 ")));

    // A Hub cannot make a live member look removed: the same proof under another device's name fails.
    let stub = after.goodbye.clone().unwrap();
    let live = w.owner.dev();
    let forged = stub.replace(&format!("device={}", b.dev()), &format!("device={live}"));
    assert!(!crate::team::goodbye::verify_stub(
        &forged,
        &b.roster(&w.team)
    ));
    assert!(crate::team::goodbye::verify_stub(&stub, &b.roster(&w.team)));

    // A plain outage (no clean exit) is not a goodbye: another member's round just goes unreachable.
    let (c, _) = w.add_member("c", Role::Writer, 22);
    w.sync_copy(&c, false);
    hub.goodbye_door.store(false, Ordering::SeqCst);
    hub.offline.store(true, Ordering::SeqCst);
    *hub.asker.lock().unwrap() = c.dev();
    round(&w, &c, &hub, now());
    let outage = client::status_inputs_for(&c.paths, &w.team, &c.dev()).unwrap();
    assert!(matches!(outage.verdict, Verdict::HubUnreachable));
}

/// Two Hubs behind one address book: the old one, and a new one that is still a restore Hub with a
/// claim door (what `team-claim-serve --restore` serves), reached by its own address.
struct Moving<'a> {
    old: &'a LocalHub,
    new: &'a LocalHub,
    new_node: &'a Node,
    new_addr: &'static str,
}

impl Hubward for Moving<'_> {
    fn dial(
        &self,
        target: &Target,
        d: &DomainId,
        f: &mut dyn FnMut(&mut Conn) -> anyhow::Result<RoundSummary>,
    ) -> Result<RoundSummary, crate::team::agent::DialError> {
        if target.addr == self.new_addr {
            self.new.dial(target, d, f)
        } else {
            self.old.dial(target, d, f)
        }
    }

    fn fetch_roster(
        &self,
        target: &Target,
        team: &TeamId,
        f: &mut dyn FnMut(&mut Conn) -> anyhow::Result<()>,
    ) -> Result<(), TransportError> {
        self.old.fetch_roster(target, team, f)
    }

    fn pin(&self, addr: &str, fp: &[u8; 32], known_hosts: &Path) -> anyhow::Result<()> {
        self.old.pin(addr, fp, known_hosts)
    }

    fn goodbye(&self, target: &Target) -> anyhow::Result<String> {
        self.old.goodbye(target)
    }

    fn claim_push(
        &self,
        _paths: &ProfilePaths,
        _team: &TeamId,
        claim: &crate::team::bootstrap::ClaimString,
        build: &mut dyn FnMut() -> anyhow::Result<Vec<crate::sync::wire::SignedOpBytes>>,
    ) -> anyhow::Result<()> {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            let door = s.spawn(|| {
                let mut conn = Conn::new(b.try_clone().unwrap(), b, claim_limits(), cancel.clone());
                crate::team::bootstrap::claim_serve_link(
                    &self.new_node.paths,
                    true,
                    &mut conn,
                    &self.new_node.secrets,
                )
            });
            let mut conn = Conn::new(a.try_clone().unwrap(), a, claim_limits(), cancel.clone());
            let r = crate::team::bootstrap::claim_client(&mut conn, claim, build);
            drop(conn);
            let _ = door.join();
            r
        })
    }
}

#[test]
fn hub_rekey_moves_the_team_and_done_means_the_new_hub_confirmed_it() {
    let w = world(1);
    let share = w.add_space("main");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "db");
    }
    let old = LocalHub::of(&w);
    *old.asker.lock().unwrap() = w.owner.dev();
    let t = now();
    assert!(round(&w, &w.owner, &old, t).roster.is_ok());

    // the new Hub: nothing on it but a restore claim for this team's genesis
    let newn = Node::hub();
    let claim = crate::team::bootstrap::hub_init_with(
        &newn.paths,
        "new.test:2222",
        true,
        Some(w.genesis),
        &newn.secrets,
    )
    .unwrap();
    let new = LocalHub::at(&w, &newn);
    *new.asker.lock().unwrap() = w.owner.dev();
    let mv = Moving {
        old: &old,
        new: &new,
        new_node: &newn,
        new_addr: "new.test:2222",
    };

    let report = crate::team::publish::rekey_all_over(
        &w.owner.paths,
        &w.team,
        &w.owner.id,
        &claim,
        t + 10,
        &mv,
    )
    .unwrap();
    assert_eq!(report.len(), 2, "the roster and the space");
    assert!(report.iter().all(|(_, done)| *done), "{report:?}");

    // the OLD Hub holds the HubKey (members still there can follow it)
    let tip = roster::hub(&old.store(&w.team)).unwrap();
    assert_eq!((tip.generation, tip.address.as_str()), (2, "new.test:2222"));
    // the NEW Hub holds the roster and the space, host included
    assert_eq!(roster::hub(&new.store(&w.team)).unwrap().generation, 2);
    let names: Vec<String> = new
        .store(&share)
        .list_hosts()
        .unwrap()
        .into_iter()
        .map(|h| h.name)
        .collect();
    assert_eq!(names, ["db"]);

    // a second run changes nothing and is still all done (resumable; the claim door is closed by now)
    let again = crate::team::publish::rekey_all_over(
        &w.owner.paths,
        &w.team,
        &w.owner.id,
        &claim,
        t + 20,
        &mv,
    )
    .unwrap();
    assert!(again.iter().all(|(_, done)| *done), "{again:?}");
}

#[test]
fn hub_rekey_reports_nothing_done_when_the_new_hub_cannot_be_reached() {
    let w = world(1);
    w.add_space("main");
    let old = LocalHub::of(&w);
    *old.asker.lock().unwrap() = w.owner.dev();
    let t = now();
    round(&w, &w.owner, &old, t);
    // a claim for a Hub that is not there: its claim door never answers
    let newn = Node::hub();
    let claim = crate::team::bootstrap::hub_init_with(
        &newn.paths,
        "new.test:2222",
        true,
        Some([9; 32]), // not this team's genesis: the door refuses the chain
        &newn.secrets,
    )
    .unwrap();
    let new = LocalHub::at(&w, &newn);
    let mv = Moving {
        old: &old,
        new: &new,
        new_node: &newn,
        new_addr: "new.test:2222",
    };
    let report = crate::team::publish::rekey_all_over(
        &w.owner.paths,
        &w.team,
        &w.owner.id,
        &claim,
        t + 10,
        &mv,
    )
    .unwrap();
    assert!(
        report.iter().all(|(_, done)| !*done),
        "nothing confirmed: {report:?}"
    );
}

#[test]
fn a_member_reports_a_removal_in_the_same_sync_that_pulled_it() {
    let w = world(1);
    w.add_space("main");
    let (a, _) = w.add_member("a", Role::Writer, 31);
    let (c, c_member) = w.add_member("c", Role::Writer, 32);
    w.sync_copy(&a, false);
    w.sync_copy(&c, false);
    let hub = LocalHub::of(&w);
    let t = now();
    let go = |who: &Node, at: i64| {
        *hub.asker.lock().unwrap() = who.dev();
        round(&w, who, &hub, at)
    };
    // everyone has synced once before the removal
    go(&a, t);
    go(&w.owner, t + 1);
    let cut = w.remove(&c_member);
    // the owner's sync puts the removal on the Hub; a's ONE sync pulls it; the owner's next sync
    // must then already hold a's report that it has it
    go(&w.owner, t + 10);
    go(&a, t + 20);
    go(&w.owner, t + 30);
    let r = seen::receipts(&w.owner.roster(&w.team), &cut).unwrap();
    assert!(
        r.reported >= 1,
        "a pulled the removal in one sync; reported {} of {}, missing {:?}",
        r.reported,
        r.total,
        r.missing
    );
}

#[test]
fn a_second_move_to_a_rebuilt_hub_finishes_every_domain() {
    let w = world(1);
    let share = w.add_space("main");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "db");
    }
    let old = LocalHub::of(&w);
    *old.asker.lock().unwrap() = w.owner.dev();
    let t = now();
    round(&w, &w.owner, &old, t);

    let move_to = |from: &LocalHub, addr: &'static str, at: i64| {
        let node = Node::hub();
        let claim = crate::team::bootstrap::hub_init_with(
            &node.paths,
            addr,
            true,
            Some(w.genesis),
            &node.secrets,
        )
        .unwrap();
        let to = LocalHub::at(&w, &node);
        *to.asker.lock().unwrap() = w.owner.dev();
        let report = {
            let mv = Moving {
                old: from,
                new: &to,
                new_node: &node,
                new_addr: addr,
            };
            crate::team::publish::rekey_all_over(
                &w.owner.paths,
                &w.team,
                &w.owner.id,
                &claim,
                at,
                &mv,
            )
            .unwrap()
        };
        (to, node, report)
    };
    let (hub2, _n2, r1) = move_to(&old, "hub2.test:2222", t + 10);
    assert!(r1.iter().all(|(_, d)| *d), "first move: {r1:?}");

    // a host published on the second Hub, then the team moves again, to a rebuilt Hub (new identity, new data)
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "on-hub2");
    }
    round(&w, &w.owner, &hub2, t + 20);
    let (hub3, _n3, r2) = move_to(&hub2, "hub3.test:2222", t + 30);
    assert!(r2.iter().all(|(_, d)| *d), "second move: {r2:?}");
    let names: Vec<String> = hub3
        .store(&share)
        .list_hosts()
        .unwrap()
        .into_iter()
        .map(|h| h.name)
        .collect();
    assert!(
        names.contains(&"db".to_string()) && names.contains(&"on-hub2".to_string()),
        "{names:?}"
    );
}

#[test]
fn a_member_whose_admission_a_cut_voided_gets_the_goodbye_door_and_the_removed_verdict() {
    let w = world(1);
    w.add_space("main");
    let (b, b_member) = w.add_member("b", Role::Admin, 41);
    w.sync_copy(&b, false);
    // b admits c while the owner is not looking (the owner never holds these ops)
    let c = Node::new();
    let cpub = c.id.public();
    {
        let bs = b.roster(&w.team);
        let basis = roster::basis_of(&bs, &b.dev()).unwrap();
        let invite = DomainId([0x44; 8]);
        roster::append(
            &bs,
            &b.id,
            OpBody::Team(TeamOp::InviteCreate {
                invite,
                approver: Approver::Any,
                role: Role::Writer,
                spaces: vec![],
                for_member: None,
                expiry: i64::MAX / 2,
                ssh_pub: cpub.ed25519_pub,
                label: "c".into(),
                basis: basis.clone(),
            }),
        )
        .unwrap();
        roster::append(
            &bs,
            &b.id,
            OpBody::Team(TeamOp::MemberAdd {
                member: ids::member_id(&w.team, &cpub.ed25519_pub),
                device: cpub.clone(),
                name: "c".into(),
                role: Role::Writer,
                invite: Some(invite),
                spaces: vec![],
                basis,
            }),
        )
        .unwrap();
        c.install(&w.team);
        copy_db(&bs, &db_path(&c, &w.team, &w.team, DomainKind::Roster));
    }
    // the Hub learns b's ops from b, THEN the owner's late removal of b arrives
    let hub = LocalHub::of(&w);
    let t = now();
    *hub.asker.lock().unwrap() = b.dev();
    round(&w, &b, &hub, t);
    w.remove(&b_member);
    *hub.asker.lock().unwrap() = w.owner.dev();
    round(&w, &w.owner, &hub, t + 5);

    // c's admission is void on the Hub; c has no member line, but it has a goodbye line with a proof
    let hub_roster = hub.store(&w.team);
    assert!(
        !roster::live_devices(&hub_roster)
            .unwrap()
            .iter()
            .any(|(d, _)| *d == c.dev()),
        "c is not a member on the Hub"
    );
    crate::team::goodbye::render_all(&hub.paths, &hub_roster, now()).unwrap();
    let stub =
        std::fs::read_to_string(crate::team::goodbye::stub_path(&hub.paths, &c.dev()).unwrap())
            .expect("a goodbye stub for the voided device");
    assert!(
        crate::team::goodbye::verify_stub(&stub, &c.roster(&w.team)),
        "c proves it from the roster it holds: {stub}"
    );
    // a stub for a device the cut does not void does not verify
    let other = stub.replace(
        &format!("device={}", c.dev()),
        &format!("device={}", w.owner.dev()),
    );
    assert!(!crate::team::goodbye::verify_stub(
        &other,
        &c.roster(&w.team)
    ));

    // c's next round ends at the goodbye door and its verdict is removed
    *hub.asker.lock().unwrap() = c.dev();
    hub.goodbye_door.store(true, Ordering::SeqCst);
    round(&w, &c, &hub, t + 10);
    let st = client::status_inputs_for(&c.paths, &w.team, &c.dev()).unwrap();
    assert!(matches!(st.verdict, Verdict::Removed));
}

#[test]
fn the_hub_lets_a_recovery_cut_device_in_to_veto_and_takes_nothing_else() {
    use crate::team::hub::{admit, Admit};
    let w = world(1);
    let share = w.add_space("main");
    let (v, v_member) = w.add_member("v", Role::Writer, 51);
    w.sync_copy(&v, false);
    let hub = LocalHub::of(&w);
    let t = now();

    // v registers a recovery device; a thief who has its phrase signs a recovery cut of v
    let thief_key = DeviceIdentity::generate();
    let reg_hash;
    {
        let vs = v.roster(&w.team);
        let basis = roster::basis_of(&vs, &v.dev()).unwrap();
        let p = crate::team::recovery::argon2_profile_const();
        reg_hash = roster::append(
            &vs,
            &v.id,
            OpBody::Team(TeamOp::MemberRecoveryRegister {
                member: v_member,
                recovery: thief_key.public(),
                argon2: sshub_sync_proto::team::Argon2Profile {
                    m_kib: p.mem_kib,
                    t: p.iters,
                    p: 1,
                },
                basis,
            }),
        )
        .unwrap()
        .hash();
    }
    *hub.asker.lock().unwrap() = v.dev();
    round(&w, &v, &hub, t);
    let mut thief = Node::new();
    thief.id = thief_key;
    thief.install(&w.team);
    copy_db(
        &hub.store(&w.team),
        &db_path(&thief, &w.team, &w.team, DomainKind::Roster),
    );
    {
        let ts = thief.roster(&w.team);
        let cut = roster::build_cut(&ts, &thief.id, &v.dev(), false).unwrap();
        roster::append(
            &ts,
            &thief.id,
            OpBody::Team(TeamOp::MemberRemove {
                member: v_member,
                cuts: vec![cut],
                basis: GrantRef {
                    op: reg_hash,
                    device: thief.dev(),
                },
            }),
        )
        .unwrap();
    }
    *hub.asker.lock().unwrap() = thief.dev();
    assert!(round(&w, &thief, &hub, t + 5).roster.is_ok());

    // v is cut, only by recovery: the Hub admits it to the roster and to nothing else
    let hub_roster = hub.store(&w.team);
    assert!(crate::team::recovery::cut_only_by_recovery(&hub_roster, &v.dev()).unwrap());
    assert_eq!(
        admit(&hub.paths, &v.dev(), &w.team).unwrap(),
        Admit::Veto { team: w.team }
    );
    assert!(matches!(
        admit(&hub.paths, &v.dev(), &share).unwrap(),
        Admit::Refused(_)
    ));
    // sshd still lets it in: its MEMBER line is rendered, not a goodbye line
    crate::team::authkeys::render(&hub.paths).unwrap();
    let rendered = std::fs::read_to_string(
        crate::team::authkeys::hub_dir(&hub.paths).join("authorized_keys.rendered"),
    )
    .unwrap();
    assert!(rendered.contains(&format!("team-serve --device {}", v.dev())));
    assert!(!rendered.contains(&format!("team-goodbye --device {}", v.dev())));

    // v's round: roster only, it pulls the cut; its spaces are refused silently
    *hub.asker.lock().unwrap() = v.dev();
    let r = round(&w, &v, &hub, t + 10);
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    assert!(r.per_space.is_empty(), "{:?}", r.per_space);
    // it vetoes, and the veto is the only thing the Hub takes from it
    let rejected = crate::team::recovery::reject_cuts(&v.paths, &v.secrets, &w.team).unwrap();
    assert_eq!(rejected.len(), 1);
    assert!(round(&w, &v, &hub, t + 20).roster.is_ok());

    // after the veto settles v is live again: the normal path admits it, to the roster and to its spaces
    let hub_roster = hub.store(&w.team);
    assert!(!crate::team::recovery::cut_only_by_recovery(&hub_roster, &v.dev()).unwrap());
    assert_eq!(
        admit(&hub.paths, &v.dev(), &w.team).unwrap(),
        Admit::Ok {
            team: w.team,
            kind: DomainKind::Roster
        }
    );
    assert!(roster::live_devices(&hub_roster)
        .unwrap()
        .iter()
        .any(|(d, _)| *d == v.dev()));
}

#[test]
fn a_device_in_the_veto_door_is_taken_nothing_but_its_own_recovery_reject() {
    use crate::sync::protocol::tests::pipe_pair;
    use serde_json::json;
    let me = DeviceIdentity::generate();
    let dev = me.public().device_id();
    let dom = DomainId([7; 8]);
    let tail = |body: OpBody, device: &DeviceId| {
        let w = world(1);
        let _ = w;
        let mut op = crate::sync::oplog::Op {
            device_id: device.clone(),
            seq: 1,
            lamport: 1,
            epoch: 0,
            prev_hash: [0; 32],
            timestamp: 1,
            alg: crate::sync::crypto::ALG_CURRENT,
            body,
            signature: [0; 64],
            domain: Some(dom.0),
        };
        op.signature = me.sign(&op.canonical_bytes());
        json!({"t": "tail", "device_id": device, "ops": [{
            "canonical": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, op.canonical_bytes()),
            "sig": hex::encode(op.signature),
        }]})
    };
    let reject = OpBody::Team(TeamOp::RecoveryReject { cut_hash: [1; 32] });
    let other = OpBody::Team(TeamOp::InviteRevoke {
        invite: DomainId([2; 8]),
    });
    let hello = json!({"t": "hello", "device_id": dev, "domain": dom.hex()});
    for (body, device, taken) in [
        (reject.clone(), dev.clone(), true),
        (other, dev.clone(), false),
        (reject, "ffffffffffffffff".to_string(), false),
    ] {
        let (mut a, mut b) = pipe_pair();
        a.send(&hello).unwrap();
        a.send(&tail(body, &device)).unwrap();
        let mut guard = crate::team::hub::LineGuard::new(&mut b, &dev, dom);
        guard.only_recovery_reject = true;
        assert!(guard.recv().is_ok());
        assert_eq!(guard.recv().is_ok(), taken);
        if !taken {
            let v = a.recv().unwrap();
            assert_eq!(v["t"], "bye", "{v}");
        }
    }
}

#[test]
fn an_op_the_hub_did_not_get_is_sent_again_by_the_next_round() {
    let w = world(1);
    w.add_space("main");
    let (c, c_member) = w.add_member("c", Role::Writer, 61);
    w.sync_copy(&c, false);
    let hub = LocalHub::of(&w);
    *hub.asker.lock().unwrap() = w.owner.dev();
    let t = now();
    round(&w, &w.owner, &hub, t);
    // the removal is signed, then the round that carries it fails (Hub down, or died mid-round)
    let cut = w.remove(&c_member);
    hub.offline.store(true, Ordering::SeqCst);
    let failed = round(&w, &w.owner, &hub, t + 10);
    assert!(failed.roster.is_err());
    assert!(
        hub.store(&w.team)
            .with_conn(|c| Ok(c.query_row(
                "SELECT COUNT(*) FROM sync_ops WHERE op_hash = ?1",
                [&cut[..]],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap()
            == 0,
        "the Hub never had it"
    );
    // nothing is marked as sent: the next round delivers it by itself
    hub.offline.store(false, Ordering::SeqCst);
    assert!(round(&w, &w.owner, &hub, t + 20).roster.is_ok());
    assert!(
        hub.store(&w.team)
            .with_conn(|c| Ok(c.query_row(
                "SELECT COUNT(*) FROM sync_ops WHERE op_hash = ?1",
                [&cut[..]],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap()
            == 1,
        "the Hub has it now"
    );
}

#[test]
fn a_recovered_device_gets_its_spaces_after_an_admin_adds_it() {
    use crate::team::recovery::{register, use_phrase_local, UseOpts};
    let w = world(1);
    let share = w.add_space("main");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "keep1");
    }
    // c: a second admin, in the space
    let (c, c_member) = w.add_member("c", Role::Admin, 71);
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        let cpub = c.id.public();
        roster::append(
            &sh,
            &w.owner.id,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share,
                members: vec![ShareMember {
                    member: c_member,
                    device: cpub,
                    name: "c".into(),
                    role: Role::Admin,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: [0; 32],
                rotate: None,
                pending_rewrap: vec![],
                history_links: vec![],
                grants: vec![],
                basis: roster::basis_of(&sh, &w.owner.dev()).unwrap(),
            }),
        )
        .unwrap();
    }
    // the owner registers a recovery phrase
    let phrase: Vec<String> = [
        "abacus",
        "abdomen",
        "abdominal",
        "abide",
        "abiding",
        "ability",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let owner_member = ids::member_id(&w.team, &w.owner.id.public().ed25519_pub);
    register(&w.owner.paths, &w.owner.secrets, &w.team, &phrase).unwrap();
    let hub = LocalHub::of(&w);
    let t = now();
    *hub.asker.lock().unwrap() = w.owner.dev();
    round(&w, &w.owner, &hub, t);
    w.sync_copy(&c, true);

    // the machine d: it holds the roster, uses the phrase (a new device of the owner's member, held)
    let d = Node::new();
    w.sync_copy(&d, false);
    let (_, rec) = use_phrase_local(
        &d.paths,
        &d.secrets,
        &w.team,
        &owner_member,
        &phrase,
        &UseOpts::default(),
    )
    .unwrap();
    // the recovery device pushes the three ops (the use flow's own round)
    *hub.asker.lock().unwrap() = rec.public().device_id();
    let pushed = client::round_over(&d.paths, &w.team, &rec, t + 10, &hub).unwrap();
    assert!(pushed.roster.is_ok(), "{:?}", pushed.roster);

    // c (admin of the space) adds d's device to the spaces
    *hub.asker.lock().unwrap() = c.dev();
    round(&w, &c, &hub, t + 20);
    let added = roster::space_device_add(&c.paths, &c.secrets, &w.team, &d.dev()).unwrap();
    assert_eq!(added.len(), 1, "one ShareMemberAdd for the one space");
    assert!(round(&w, &c, &hub, t + 30)
        .per_space
        .iter()
        .all(|(_, r)| r.is_ok()));

    // d's next rounds hold the space and its host
    *hub.asker.lock().unwrap() = d.dev();
    let r = round(&w, &d, &hub, t + 40);
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    let r2 = round(&w, &d, &hub, t + 50);
    assert!(
        r.per_space
            .iter()
            .chain(r2.per_space.iter())
            .any(|(s, x)| *s == share && x.is_ok()),
        "d rounded the space: {:?} {:?}",
        r.per_space,
        r2.per_space
    );
    let roster = d.roster(&w.team);
    let sh = domain::open_share(&d.paths, &w.team, &share, &roster).unwrap();
    assert!(sh.list_hosts().unwrap().iter().any(|h| h.name == "keep1"));
}

#[test]
fn a_device_admitted_only_by_the_self_add_rule_is_taken_nothing_but_its_own_addition() {
    use crate::sync::protocol::tests::pipe_pair;
    use serde_json::json;
    let me = DeviceIdentity::generate();
    let other_dev = DeviceIdentity::generate();
    let dev = me.public().device_id();
    let dom = DomainId([7; 8]);
    let member = |d: &DeviceIdentity| ShareMember {
        member: DomainId([1; 8]),
        device: d.public(),
        name: "x".into(),
        role: Role::Admin,
        invite: None,
    };
    let add = |members: Vec<ShareMember>| {
        OpBody::Team(TeamOp::ShareMemberAdd {
            share: dom,
            members,
            history: HistoryMode::Full,
            baseline: [0; 32],
            rotate: None,
            pending_rewrap: vec![],
            history_links: vec![],
            grants: vec![],
            basis: GrantRef {
                op: [3; 32],
                device: dev.clone(),
            },
        })
    };
    let tail = |body: OpBody, device: &DeviceId| {
        let mut op = crate::sync::oplog::Op {
            device_id: device.clone(),
            seq: 1,
            lamport: 1,
            epoch: 0,
            prev_hash: [0; 32],
            timestamp: 1,
            alg: crate::sync::crypto::ALG_CURRENT,
            body,
            signature: [0; 64],
            domain: Some(dom.0),
        };
        op.signature = me.sign(&op.canonical_bytes());
        json!({"t": "tail", "device_id": device, "ops": [{
            "canonical": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, op.canonical_bytes()),
            "sig": hex::encode(op.signature),
        }]})
    };
    let hello = json!({"t": "hello", "device_id": dev, "domain": dom.hex()});
    let cases: Vec<(OpBody, DeviceId, bool)> = vec![
        (add(vec![member(&me)]), dev.clone(), true),
        // names another device: not a self-add
        (add(vec![member(&other_dev)]), dev.clone(), false),
        // names itself and another: not THE self-add
        (
            add(vec![member(&me), member(&other_dev)]),
            dev.clone(),
            false,
        ),
        // anything else
        (
            OpBody::Team(TeamOp::InviteRevoke {
                invite: DomainId([2; 8]),
            }),
            dev.clone(),
            false,
        ),
        // a self-add signed in another device's name
        (
            add(vec![member(&me)]),
            "ffffffffffffffff".to_string(),
            false,
        ),
    ];
    for (body, device, taken) in cases {
        let (mut a, mut b) = pipe_pair();
        a.send(&hello).unwrap();
        a.send(&tail(body, &device)).unwrap();
        let mut guard = crate::team::hub::LineGuard::new(&mut b, &dev, dom);
        guard.only_self_add = true;
        assert!(guard.recv().is_ok());
        assert_eq!(guard.recv().is_ok(), taken);
        if !taken {
            let v = a.recv().unwrap();
            assert_eq!(v["t"], "bye", "{v}");
        }
    }
}

#[test]
fn a_solo_owner_on_a_new_machine_rejoins_the_space_through_the_hub() {
    use crate::team::hub::{admit, Admit};
    use crate::team::recovery::{register, self_add_spaces, use_phrase_local, UseOpts};
    let w = world(1);
    let share = w.add_space("main");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "keep1");
    }
    // a writer who is no space admin and no owner
    let (stranger, _) = w.add_member("s", Role::Writer, 81);
    let phrase: Vec<String> = [
        "abacus",
        "abdomen",
        "abdominal",
        "abide",
        "abiding",
        "ability",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let owner_member = ids::member_id(&w.team, &w.owner.id.public().ed25519_pub);
    register(&w.owner.paths, &w.owner.secrets, &w.team, &phrase).unwrap();
    let hub = LocalHub::of(&w);
    let t = now();
    *hub.asker.lock().unwrap() = w.owner.dev();
    round(&w, &w.owner, &hub, t);
    w.sync_copy(&stranger, false);

    // the owner's only device is lost; the new machine uses the phrase, the old device is cut
    let n = Node::new();
    w.sync_copy(&n, false);
    let old = w.owner.dev();
    let (used, rec) = use_phrase_local(
        &n.paths,
        &n.secrets,
        &w.team,
        &owner_member,
        &phrase,
        &UseOpts {
            cut: vec![old],
            new_phrase: None,
        },
    )
    .unwrap();
    assert_eq!(used.new_device, n.dev());
    *hub.asker.lock().unwrap() = rec.public().device_id();
    let pushed = client::round_over(&n.paths, &w.team, &rec, t + 10, &hub).unwrap();
    assert!(pushed.roster.is_ok(), "{:?}", pushed.roster);

    // the Hub's decision for the new device on the space, and for a device that is not eligible
    assert_eq!(
        admit(&hub.paths, &n.dev(), &share).unwrap(),
        Admit::SelfAdd { team: w.team }
    );
    assert!(matches!(
        admit(&hub.paths, &stranger.dev(), &share).unwrap(),
        Admit::Refused(_)
    ));

    // rejoin_spaces, step by step through the in-process Hub: read round, self-add, push round
    *hub.asker.lock().unwrap() = n.dev();
    let read = client::round_over(&n.paths, &w.team, &n.id, t + 20, &hub).unwrap();
    assert!(read.roster.is_ok(), "{:?}", read.roster);
    assert!(
        read.per_space.iter().any(|(s, r)| *s == share && r.is_ok()),
        "the space was read: {:?}",
        read.per_space
    );
    // the read round already signed and pushed the add (the heal in round_over): the explicit signing step of
    // `rejoin_spaces` finds nothing left to do
    assert!(!self_add_spaces(&n.paths, &n.id, &w.team, &n.dev()).unwrap());
    let push = client::round_over(&n.paths, &w.team, &n.id, t + 30, &hub).unwrap();
    assert!(
        push.per_space.iter().any(|(s, r)| *s == share && r.is_ok()),
        "{:?}",
        push.per_space
    );

    // the Hub applied it: the new device is a live space member there now, and the normal path admits it
    let hub_share = hub.store(&share);
    assert!(roster::space_members(&hub_share).unwrap().iter().any(|r| {
        r.device == n.dev() && r.role == Role::Admin && r.state == roster::MemberState::Active
    }));
    assert_eq!(
        admit(&hub.paths, &n.dev(), &share).unwrap(),
        Admit::Ok {
            team: w.team,
            kind: DomainKind::Share
        }
    );
    // and it lists the host
    let n_roster = n.roster(&w.team);
    let n_share = domain::open_share(&n.paths, &w.team, &share, &n_roster).unwrap();
    assert!(n_share
        .list_hosts()
        .unwrap()
        .iter()
        .any(|h| h.name == "keep1"));

    // a device that is not eligible is still refused for the space, silently
    *hub.asker.lock().unwrap() = stranger.dev();
    let r = round(&w, &stranger, &hub, t + 40);
    assert!(r.per_space.is_empty(), "{:?}", r.per_space);
}

#[test]
fn a_failed_rejoin_heals_in_the_next_plain_sync_round() {
    use crate::team::recovery::{register, use_phrase_local, UseOpts};
    let w = world(1);
    let share = w.add_space("main");
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "keep1");
    }
    let phrase: Vec<String> = [
        "abacus",
        "abdomen",
        "abdominal",
        "abide",
        "abiding",
        "ability",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let owner_member = ids::member_id(&w.team, &w.owner.id.public().ed25519_pub);
    register(&w.owner.paths, &w.owner.secrets, &w.team, &phrase).unwrap();
    let hub = LocalHub::of(&w);
    let t = now();
    *hub.asker.lock().unwrap() = w.owner.dev();
    round(&w, &w.owner, &hub, t);
    let n = Node::new();
    w.sync_copy(&n, false);
    let (_, rec) = use_phrase_local(
        &n.paths,
        &n.secrets,
        &w.team,
        &owner_member,
        &phrase,
        &UseOpts {
            cut: vec![w.owner.dev()],
            new_phrase: None,
        },
    )
    .unwrap();
    *hub.asker.lock().unwrap() = rec.public().device_id();
    assert!(client::round_over(&n.paths, &w.team, &rec, t + 10, &hub)
        .unwrap()
        .roster
        .is_ok());

    // the rejoin's own rounds fail: the Hub is down
    *hub.asker.lock().unwrap() = n.dev();
    hub.offline.store(true, Ordering::SeqCst);
    assert!(client::round_over(&n.paths, &w.team, &n.id, t + 20, &hub)
        .unwrap()
        .roster
        .is_err());
    hub.offline.store(false, Ordering::SeqCst);

    // the next PLAIN round (no recovery verb) reads the space, signs the self-add and pushes it
    let r = client::round_over(&n.paths, &w.team, &n.id, t + 30, &hub).unwrap();
    assert!(r.roster.is_ok(), "{:?}", r.roster);
    assert!(
        r.per_space.iter().any(|(s, x)| *s == share && x.is_ok()),
        "{:?}",
        r.per_space
    );
    let in_space = |db: &LauncherStore| {
        roster::space_members(db).unwrap().into_iter().any(|m| {
            m.device == n.dev() && m.role == Role::Admin && m.state == roster::MemberState::Active
        })
    };
    assert!(in_space(&hub.store(&share)), "the Hub has the self-add");
    let n_roster = n.roster(&w.team);
    let n_share = domain::open_share(&n.paths, &w.team, &share, &n_roster).unwrap();
    assert!(n_share
        .list_hosts()
        .unwrap()
        .iter()
        .any(|h| h.name == "keep1"));

    // idempotent: another round adds nothing
    let mine = |db: &LauncherStore| -> i64 {
        db.with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM sync_ops WHERE device_id = ?1 AND kind = 'ShareMemberAdd'",
                [n.dev()],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    };
    assert_eq!(mine(&hub.store(&share)), 1);
    client::round_over(&n.paths, &w.team, &n.id, t + 40, &hub).unwrap();
    assert_eq!(mine(&hub.store(&share)), 1, "no second self-add");
}

#[test]
fn a_recovery_registration_reaches_the_hub_and_its_keys_only_with_a_roster_round() {
    // The e2e sequence of Q8: a solo owner creates the team (the claim door delivers the genesis), registers a
    // recovery phrase, publishes a host, then loses the device. Measured here, each step:
    use crate::team::hub::{admit, Admit};
    use crate::team::recovery::{derive, register};
    let w = world(1);
    let share = w.add_space("main");
    let hub = LocalHub::of(&w); // what the claim door left on the Hub: the genesis and the space
    crate::team::authkeys::render(&hub.paths).unwrap();
    let phrase: Vec<String> = [
        "abacus",
        "abdomen",
        "abdominal",
        "abide",
        "abiding",
        "ability",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let owner_member = ids::member_id(&w.team, &w.owner.id.public().ed25519_pub);
    // `team create` offers the phrase: register appends locally (lane C's create verb does not deliver)
    register(&w.owner.paths, &w.owner.secrets, &w.team, &phrase).unwrap();
    // `team publish`: a host op in the space, local
    {
        let roster = w.owner.roster(&w.team);
        let sh = domain::open_share(&w.owner.paths, &w.team, &share, &roster).unwrap();
        add_host(&sh, &w.owner.id, "keep1");
    }
    let rec = derive(&w.team, &owner_member, &phrase).unwrap();
    let rec_dev = rec.public().device_id();
    let rendered = || {
        std::fs::read_to_string(
            crate::team::authkeys::hub_dir(&hub.paths).join("authorized_keys.rendered"),
        )
        .unwrap()
    };

    // (a) measured: the Hub holds no registration yet, so the recovery key has no line and cannot log in
    assert!(matches!(
        admit(&hub.paths, &rec_dev, &w.team).unwrap(),
        Admit::Refused(_)
    ));
    assert!(
        !rendered().contains(&rec_dev),
        "no key line for the recovery device"
    );

    // (b) and (c) measured: one ROSTER round of the owner delivers it; the Hub renders after the commit and
    // the renderer lists the recovery device
    *hub.asker.lock().unwrap() = w.owner.dev();
    assert!(round(&w, &w.owner, &hub, now()).roster.is_ok());
    assert!(
        rendered().contains(&format!("team-serve --device {rec_dev}")),
        "the commit re-rendered, with the recovery key"
    );
    assert_eq!(
        admit(&hub.paths, &rec_dev, &w.team).unwrap(),
        Admit::Ok {
            team: w.team,
            kind: DomainKind::Roster
        }
    );
}
