//! Lane H2 tests: bootstrap, claim door, invites, the join protocol and the relay mailbox.
//!
//! Sessions run over in-memory pipes or, for the relay, over unix socket pairs wrapped in `Conn`. Roster
//! building uses lane A's `roster::append` and authority (the member/invite rules are theirs).

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use sha2::{Digest, Sha256};
use sshub_sync_proto::enroll_core::{
    terminal_confirm_message, transcript_hash, Confirm, Party, RESPONDER,
};
use sshub_sync_proto::team::{
    Approver, DomainId, InviteId, MemberId, Preset, Role, ShareId, TeamId, TeamOp,
};
use tempfile::TempDir;

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::{DeviceIdentity, DevicePublic};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{Op, OpBody};
use crate::sync::protocol::tests::pipe_pair;
use crate::sync::protocol::SyncLink;
use crate::sync::transport::Conn;
use crate::team::bootstrap::{self, ClaimString};
use crate::team::invite::{self, InviteLink};
use crate::team::join::{
    self, AdminCtx, Decision, JoinError, JoinMsg, JoinOutcome, JoinerCtx, Reply,
};
use crate::team::{agent, authkeys, domain, relay, roster};

// ---- fixtures ----

struct Mem(Mutex<HashMap<String, String>>);

impl PasswordStore for Mem {
    fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, v: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(key.into(), v.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

/// One computer: its own profile root and credential store.
struct Pc {
    _dir: TempDir,
    paths: ProfilePaths,
    pw: Mem,
}

fn pc() -> Pc {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let paths = ProfilePaths {
        data_root: root.clone(),
        id: "t".into(),
        name: "t".into(),
        root: root.clone(),
        config_file: root.join("config.toml"),
        ssh_config: root.join("ssh_config"),
        compat: true,
    };
    Pc {
        _dir: dir,
        paths,
        pw: Mem(Mutex::new(HashMap::new())),
    }
}

fn roster_of(p: &Pc, team: &TeamId) -> LauncherStore {
    domain::open(&p.paths, team, team, DomainKind::Roster).unwrap()
}

fn now() -> i64 {
    crate::store::now_ts()
}

fn op_count(p: &Pc, team: &TeamId) -> usize {
    bootstrap::roster_ops(&roster_of(p, team)).unwrap().len()
}

/// A team made locally (no Hub): the genesis and "main" through the same builder `team_create` uses.
struct Team {
    owner: Pc,
    team: TeamId,
    share: ShareId,
    claim: ClaimString,
}

fn claim_for(relay: &DevicePublic) -> ClaimString {
    ClaimString {
        hub: "hub.example:2222".into(),
        hub_fp: [7; 32],
        hub_device: relay.device_id(),
        hub_pub: relay.clone(),
        ssh_seed: [1; 32],
        code: [2; 32],
        genesis: None,
    }
}

fn make_team() -> Team {
    let owner = pc();
    let id = DeviceIdentity::generate();
    let relay = DeviceIdentity::generate();
    let nonce = [9u8; 16];
    let team = bootstrap::team_id_of(&id.public().ed25519_pub, &nonce);
    bootstrap::install_team_identity(&owner.paths, &owner.pw, &team, &id).unwrap();
    let claim = claim_for(&relay.public());
    let (_, share) = bootstrap::build_genesis(
        &owner.paths,
        &owner.pw,
        &id,
        "Acme",
        Preset::Small,
        nonce,
        &team,
        &claim,
    )
    .unwrap();
    Team {
        owner,
        team,
        share,
        claim,
    }
}

fn mk_invite(t: &Team, label: &str, role: Role, at: i64) -> (InviteLink, roster::InviteRow) {
    let (link, _) = invite::invite_create_local(
        &t.owner.paths,
        &t.owner.pw,
        &t.team,
        label,
        role,
        &[],
        Approver::Any,
        None,
        at,
    )
    .unwrap();
    let row = roster::invite(&roster_of(&t.owner, &t.team), &link.invite)
        .unwrap()
        .unwrap();
    (link, row)
}

fn active(p: &Pc, team: &TeamId) -> Vec<(String, Role)> {
    roster::members(&roster_of(p, team))
        .unwrap()
        .into_iter()
        .filter(|m| matches!(m.state, roster::MemberState::Active))
        .map(|m| (m.device, m.role))
        .collect()
}

fn is_active(p: &Pc, team: &TeamId, dev: &str) -> Option<Role> {
    active(p, team)
        .into_iter()
        .find(|(d, _)| d == dev)
        .map(|(_, r)| r)
}

// ---- a join session driven end to end over any two links ----

struct Run {
    admin: anyhow::Result<join::ApprovedJoin>,
    joiner: anyhow::Result<JoinOutcome>,
    replies: Vec<String>,
    words: String,
}

type Typing = dyn Fn(&str) -> Vec<(String, String)> + Sync;

struct Opts<'a> {
    joiner_screen: bool,
    admin_screen: bool,
    /// What the admin's hub_fp is (differs from the joiner's link in the swap tests).
    admin_hub_fp: [u8; 32],
    /// (label, typed words) the person types, given the words the joiner's screen shows.
    typing: &'a Typing,
    before_typing: &'a (dyn Fn() + Sync),
}

fn right(label: &str) -> impl Fn(&str) -> Vec<(String, String)> + '_ {
    move |w: &str| vec![(label.to_string(), w.replace('-', " ").to_uppercase())]
}

fn drive<LJ: SyncLink + Send, LA: SyncLink + Send>(
    t: &Team,
    link: &InviteLink,
    row: &roster::InviteRow,
    joiner: &Pc,
    mut lj: LJ,
    mut la: LA,
    o: Opts<'_>,
) -> Run {
    let admin_id = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    let jid = domain::identity(&joiner.paths, &joiner.pw, &link.team).unwrap();
    let me = jid.public();
    let (words_tx, words_rx) = channel::<String>();
    let seen = Mutex::new(String::new());
    let (hello_tx, _hello_rx) = channel();
    let (dec_tx, dec_rx) = channel();
    let (rep_tx, rep_rx) = channel();
    let gate = join::Gate {
        hello: hello_tx,
        decision: dec_rx,
        reply: rep_tx,
    };
    let (admin_hub_fp, admin_screen, joiner_screen, typing, before) = (
        o.admin_hub_fp,
        o.admin_screen,
        o.joiner_screen,
        o.typing,
        o.before_typing,
    );
    let admin_ref = &admin_id;
    std::thread::scope(|s| {
        let admin = s.spawn(move || {
            let cx = AdminCtx {
                team: t.team,
                invite: row,
                hub_fp: admin_hub_fp,
                id: admin_ref,
                screen: admin_screen,
            };
            join::admin_session(&mut la, &cx, &gate, Duration::from_secs(20), &mut |j, n| {
                join::approve_member(&t.owner.paths, admin_ref, &t.team, row, j, n)
            })
        });
        let human = s.spawn(move || {
            let mut replies = Vec::new();
            let Ok(w) = words_rx.recv_timeout(Duration::from_secs(20)) else {
                return replies;
            };
            before();
            for (label, typed) in typing(&w) {
                // The admin may already have ended the session (an abort before any decision, as
                // without a screen bit): its end of the gate is gone, and that is not a failure here.
                if dec_tx.send(Decision { label, typed }).is_err() {
                    break;
                }
            }
            while let Ok(r) = rep_rx.recv_timeout(Duration::from_secs(10)) {
                match r {
                    Reply::WrongWords { left } => replies.push(format!("wrong:{left}")),
                    Reply::Done(Ok(_)) => {
                        replies.push("done:ok".into());
                        break;
                    }
                    Reply::Done(Err(_)) => {
                        replies.push("done:err".into());
                        break;
                    }
                }
            }
            replies
        });
        let cx = JoinerCtx {
            link,
            id: &jid,
            name: "joes-laptop",
            screen: joiner_screen,
        };
        let joiner_res = join::joiner_session(
            &mut lj,
            &cx,
            &mut |w| {
                *seen.lock().unwrap() = w.to_string();
                let _ = words_tx.send(w.to_string());
            },
            &mut |r| join::finish_join(&joiner.paths, link, &me, r),
        );
        drop(lj);
        drop(words_tx);
        Run {
            admin: admin.join().unwrap(),
            joiner: joiner_res,
            replies: human.join().unwrap(),
            words: seen.lock().unwrap().clone(),
        }
    })
}

fn nothing() {}

fn pipe_run(t: &Team, link: &InviteLink, row: &roster::InviteRow, joiner: &Pc, o: Opts<'_>) -> Run {
    let (cj, ca) = pipe_pair();
    drive(t, link, row, joiner, cj, ca, o)
}

fn std_opts<'a>(t: &Team, typing: &'a Typing) -> Opts<'a> {
    Opts {
        joiner_screen: true,
        admin_screen: true,
        admin_hub_fp: t.claim.hub_fp,
        typing,
        before_typing: &nothing,
    }
}

// ---- bootstrap ----

#[test]
fn claim_string_pins_fingerprint_and_hub_id() {
    let hub = pc();
    let c = bootstrap::hub_init_with(&hub.paths, "hub.example:2222", false, None, &hub.pw).unwrap();
    let pubf = std::fs::read_to_string(
        authkeys::hub_dir(&hub.paths).join("ssh-host-keys/ssh_host_ed25519_key.pub"),
    )
    .unwrap();
    let blob = STANDARD
        .decode(pubf.split_whitespace().nth(1).unwrap())
        .unwrap();
    assert_eq!(
        c.hub_fp,
        <[u8; 32]>::from(Sha256::digest(&blob)),
        "hub_fp is SHA-256 of the host key blob"
    );
    assert_eq!(c.hub_fp, bootstrap::host_key_fp(&hub.paths).unwrap());
    assert_eq!(
        c.hub_device,
        domain::hub_identity(&hub.paths, &hub.pw)
            .unwrap()
            .public()
            .device_id()
    );
    assert_eq!(
        c.hub_pub,
        domain::hub_identity(&hub.paths, &hub.pw).unwrap().public()
    );
    assert_eq!(c.hub, "hub.example:2222");

    let s = bootstrap::claim_encode(&c);
    assert!(s.starts_with("sshub-claim:1:"));
    assert_eq!(bootstrap::claim_parse(&s).unwrap(), c);
    let json = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(&s["sshub-claim:1:".len()..])
            .unwrap(),
    )
    .unwrap();
    let at: Vec<usize> = [
        "\"hub\"",
        "\"hub_fp\"",
        "\"hub_device\"",
        "\"hub_pub\"",
        "\"ssh_seed\"",
        "\"code\"",
        "\"genesis\":null",
    ]
    .iter()
    .map(|k| json.find(k).unwrap())
    .collect();
    assert!(
        at.windows(2).all(|w| w[0] < w[1]),
        "field order of the struct: {json}"
    );
    assert!(bootstrap::claim_parse(&s.replace("claim:1:", "claim:2:")).is_err());
    assert!(
        bootstrap::claim_parse(&format!("{s}=")).is_err(),
        "padding is not canonical"
    );

    let dir = authkeys::hub_dir(&hub.paths);
    let stored = std::fs::read_to_string(dir.join("claim.hash")).unwrap();
    assert_eq!(
        stored.trim(),
        hex::encode(Sha256::digest(c.code)),
        "only SHA-256 of the code is stored"
    );
    assert!(!stored.contains(&hex::encode(c.code)));
    let door = bootstrap::claim_door_open(&hub.paths).unwrap().unwrap();
    assert!(!door.restore);
    assert_eq!(
        door.ssh_pub,
        agent::identity_from_seed(&c.ssh_seed).public().ed25519_pub
    );
    let rendered = std::fs::read_to_string(dir.join("authorized_keys.rendered")).unwrap();
    assert!(
        rendered.contains("team-claim-serve"),
        "the claim door is open after init"
    );
}

#[test]
fn claim_hub_device_matches_hub_pub() {
    let hub = pc();
    let c = bootstrap::hub_init_with(&hub.paths, "hub.example:2222", false, None, &hub.pw).unwrap();
    assert_eq!(c.hub_device, c.hub_pub.device_id());
    assert_eq!(c.genesis, None);
    // a claim whose hub_device names another device than hub_pub is refused
    let other = DeviceIdentity::generate().public();
    let forged = ClaimString {
        hub_device: other.device_id(),
        ..c.clone()
    };
    let e = bootstrap::claim_parse(&bootstrap::claim_encode(&forged)).unwrap_err();
    assert!(
        e.to_string()
            .contains("hub_device is not the device id of hub_pub"),
        "{e}"
    );
    // a restore claim carries its genesis through encode/parse
    let with_g = ClaimString {
        genesis: Some([9; 32]),
        ..c
    };
    assert_eq!(
        bootstrap::claim_parse(&bootstrap::claim_encode(&with_g)).unwrap(),
        with_g
    );
}

/// The creator's side and the Hub's side of one claim, over a pipe. Returns (client, server exit code).
fn claim_over_pipe(
    hub: &Pc,
    claim: &ClaimString,
    restore: bool,
    build: impl FnOnce() -> anyhow::Result<Vec<(Vec<u8>, [u8; 64])>>,
) -> (anyhow::Result<()>, i32) {
    let (mut c, mut h) = pipe_pair();
    std::thread::scope(|s| {
        let server =
            s.spawn(|| bootstrap::claim_serve_link(&hub.paths, restore, &mut h, &hub.pw).unwrap());
        let client = bootstrap::claim_client(&mut c, claim, build);
        drop(c);
        (client, server.join().unwrap())
    })
}

/// A fresh owner whose genesis names `hub`'s real relay device and key.
fn genesis_for(hub: &Pc, claim: &ClaimString) -> (Pc, TeamId, anyhow::Result<()>, i32) {
    let owner = pc();
    let id = DeviceIdentity::generate();
    let nonce = [5u8; 16];
    let team = bootstrap::team_id_of(&id.public().ed25519_pub, &nonce);
    bootstrap::install_team_identity(&owner.paths, &owner.pw, &team, &id).unwrap();
    let (client, code) = claim_over_pipe(hub, claim, false, || {
        let (op, _) = bootstrap::build_genesis(
            &owner.paths,
            &owner.pw,
            &id,
            "Acme",
            Preset::Small,
            nonce,
            &team,
            claim,
        )?;
        Ok(vec![(op.canonical_bytes(), op.signature)])
    });
    (owner, team, client, code)
}

#[test]
fn claim_door_closes_after_genesis() {
    let hub = pc();
    let claim =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", false, None, &hub.pw).unwrap();
    let dir = authkeys::hub_dir(&hub.paths);
    assert!(dir.join("claim.hash").exists());
    let (_owner, team, client, code) = genesis_for(&hub, &claim);
    client.unwrap();
    assert_eq!(code, 0);
    assert!(!dir.join("claim.hash").exists(), "claim.hash deleted");
    assert!(!dir.join("claim.restore").exists());
    assert!(bootstrap::claim_door_open(&hub.paths).unwrap().is_none());
    let rendered = std::fs::read_to_string(dir.join("authorized_keys.rendered")).unwrap();
    assert!(
        !rendered.contains("team-claim-serve"),
        "the claim line is gone after the next render"
    );
    assert!(
        dir.join("ssh-host-keys/ssh_host_ed25519_key").exists(),
        "host key kept"
    );
    assert!(bootstrap::roster_ops_stored(&hub.paths).unwrap());
    let hub_roster = roster_of(&hub, &team);
    assert!(roster::members(&hub_roster)
        .unwrap()
        .iter()
        .any(|m| matches!(m.state, roster::MemberState::Active)));
    // init refuses once a genesis is stored
    let e =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", false, None, &hub.pw).unwrap_err();
    assert!(e.to_string().contains("already has a team"), "{e}");
}

#[test]
fn second_genesis_refused() {
    let hub = pc();
    let claim =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", false, None, &hub.pw).unwrap();
    let dir = authkeys::hub_dir(&hub.paths);
    let hash = std::fs::read(dir.join("claim.hash")).unwrap();
    let pubk = std::fs::read(dir.join("claim.pub")).unwrap();
    let (_o1, team, first, _) = genesis_for(&hub, &claim);
    first.unwrap();
    let before = op_count(&hub, &team);
    // Plant the claim files again, as a crashed removal or an attacker with disk access would leave them.
    std::fs::write(dir.join("claim.hash"), hash).unwrap();
    std::fs::write(dir.join("claim.pub"), pubk).unwrap();
    assert!(
        bootstrap::claim_door_open(&hub.paths).unwrap().is_none(),
        "a stored genesis keeps the door shut"
    );
    let (_o2, _t2, second, code) = genesis_for(&hub, &claim);
    let e = second.unwrap_err();
    assert!(e.to_string().contains("already set up"), "{e}");
    assert_eq!(code, 1);
    assert_eq!(op_count(&hub, &team), before, "nothing was added");
    assert_eq!(
        domain::teams(&hub.paths).unwrap().len(),
        1,
        "no second team directory"
    );
}

#[test]
fn restore_door_accepts_only_a_verifying_chain() {
    let t = make_team();
    let ops = bootstrap::export_roster(&t.owner.paths, &t.team).unwrap();
    let genesis = bootstrap::genesis_hash(&roster_of(&t.owner, &t.team)).unwrap();
    let hub = pc();
    let claim =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", true, Some(genesis), &hub.pw)
            .unwrap();
    assert_eq!(claim.genesis, Some(genesis));
    assert!(
        bootstrap::claim_door_open(&hub.paths)
            .unwrap()
            .unwrap()
            .restore
    );
    // the normal door does not open a restore claim
    let (_, code) = claim_over_pipe(&hub, &claim, false, || anyhow::bail!("not reached"));
    assert_eq!(code, 1);
    // a chain with a broken signature is refused and leaves nothing
    let mut bad = ops.clone();
    bad.last_mut().unwrap().1[0] ^= 1;
    let (client, code) = claim_over_pipe(&hub, &claim, true, || Ok(bad));
    assert!(client.is_err());
    assert_eq!(code, 1);
    assert!(!domain::team_dir(&hub.paths, &t.team).exists());
    assert!(
        bootstrap::claim_door_open(&hub.paths).unwrap().is_some(),
        "a failed restore keeps the door"
    );
    // the real chain
    let (client, code) = claim_over_pipe(&hub, &claim, true, || Ok(ops.clone()));
    client.unwrap();
    assert_eq!(code, 0);
    let mut a = roster_of(&t.owner, &t.team).sync_chain_heads().unwrap();
    let mut b = roster_of(&hub, &t.team).sync_chain_heads().unwrap();
    a.sort();
    b.sort();
    assert_eq!(a, b, "the Hub holds the exported chain");
    assert!(bootstrap::claim_door_open(&hub.paths).unwrap().is_none());
}

#[test]
fn restore_door_refuses_other_genesis() {
    let t = make_team();
    let ops = bootstrap::export_roster(&t.owner.paths, &t.team).unwrap();
    let genesis = bootstrap::genesis_hash(&roster_of(&t.owner, &t.team)).unwrap();
    let hub = pc();
    // init --restore without a genesis is refused
    let e =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", true, None, &hub.pw).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Can't initialise: --restore needs --genesis <hash>"
    );
    // the Hub expects another genesis than the pushed chain starts from
    let claim =
        bootstrap::hub_init_with(&hub.paths, "hub.example:2222", true, Some([3; 32]), &hub.pw)
            .unwrap();
    assert_ne!(claim.genesis, Some(genesis));
    let (client, code) = claim_over_pipe(&hub, &claim, true, || Ok(ops.clone()));
    let e = client.unwrap_err();
    assert_eq!(
        e.to_string(),
        "Can't restore: this roster does not start from the genesis this Hub was told to expect."
    );
    assert_eq!(code, 1);
    assert!(!domain::team_dir(&hub.paths, &t.team).exists());
    assert!(
        bootstrap::claim_door_open(&hub.paths).unwrap().is_some(),
        "a refused restore keeps the door"
    );
}

#[test]
fn export_roster_is_verifiable_signed_ops() {
    let t = make_team();
    let ops = bootstrap::export_roster(&t.owner.paths, &t.team).unwrap();
    assert!(ops.len() >= 2, "TeamCreate and ShareCreate");
    let decoded: Vec<Op> = ops
        .iter()
        .map(|(c, s)| Op::from_canonical(c, *s).unwrap())
        .collect();
    let genesis = bootstrap::genesis_hash(&roster_of(&t.owner, &t.team)).unwrap();
    let create = decoded
        .iter()
        .find(|o| bootstrap::is_team_create(o))
        .unwrap();
    assert_eq!(create.hash(), genesis);
    let OpBody::Team(TeamOp::TeamCreate {
        owner,
        hub,
        relay,
        name,
        min_format,
        ..
    }) = &create.body
    else {
        panic!()
    };
    assert!(create.verify(&owner.device.ed25519_pub));
    assert_eq!(hub.address, "hub.example:2222");
    assert_eq!(relay.device_id(), t.claim.hub_device);
    assert_eq!(name, "Acme");
    assert_eq!(*min_format, sshub_sync_proto::team::TEAM_FORMAT);
}

#[test]
fn hub_host_key_scan_compare_writes_per_team_known_hosts() {
    let key = [0x42u8; 32];
    let mut blob = vec![0, 0, 0, 11];
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&[0, 0, 0, 32]);
    blob.extend_from_slice(&key);
    let b64 = STANDARD.encode(&blob);
    let fp: [u8; 32] = Sha256::digest(&blob).into();
    let scan =
        format!("# hub.example:2222 SSH-2.0-OpenSSH_9.2\n[hub.example]:2222 ssh-ed25519 {b64}\n");

    let a = pc();
    let ta: TeamId = DomainId([1; 8]);
    let tb: TeamId = DomainId([2; 8]);
    let ka = domain::team_dir(&a.paths, &ta).join("known_hosts");
    let kb = domain::team_dir(&a.paths, &tb).join("known_hosts");
    bootstrap::pin_write(&scan, "hub.example:2222", &fp, &ka).unwrap();
    assert_eq!(
        std::fs::read_to_string(&ka).unwrap(),
        format!("[hub.example]:2222 ssh-ed25519 {b64}\n")
    );
    assert!(!kb.exists(), "another team's file is untouched");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&ka).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // port 22 is written bare
    let k22 = a.paths.root.join("k22");
    bootstrap::pin_write(&scan, "hub.example:22", &fp, &k22).unwrap();
    assert!(std::fs::read_to_string(&k22)
        .unwrap()
        .starts_with("hub.example ssh-ed25519 "));

    // mismatch aborts and writes nothing
    let mut wrong = fp;
    wrong[0] ^= 1;
    let e = bootstrap::pin_write(&scan, "hub.example:2222", &wrong, &kb).unwrap_err();
    assert!(e.to_string().contains("does not match"), "{e}");
    assert!(!kb.exists());
    // so does a Hub that offers no ed25519 key, and one that is not there at all
    assert!(bootstrap::pin_write("# nothing\n", "hub.example:2222", &fp, &kb).is_err());
    assert!(bootstrap::pin_hub_host_key("127.0.0.1:1", &fp, &kb).is_err());
    assert!(!kb.exists());
}

#[test]
fn team_create_refuses_bad_names_before_touching_anything() {
    let p = pc();
    let claim = claim_for(&DeviceIdentity::generate().public());
    for bad in ["a/b", "x@y", "", "tab\t"] {
        let e = bootstrap::team_create(&p.paths, &p.pw, bad, &claim, Preset::Small).unwrap_err();
        assert!(e.to_string().starts_with("Can't create the team:"), "{e}");
    }
    assert!(domain::teams(&p.paths).unwrap().is_empty());
}

// ---- invites ----

#[test]
fn invite_link_roundtrip() {
    let l = InviteLink {
        hub: "hub.example:2222".into(),
        hub_fp: [0xab; 32],
        hub_device: "0123456789abcdef".into(),
        genesis: [0xcd; 32],
        team: DomainId([1, 2, 3, 4, 5, 6, 7, 8]),
        approver: Approver::Any,
        invite: DomainId([8, 7, 6, 5, 4, 3, 2, 1]),
        ssh_seed: [0xef; 32],
    };
    let s = invite::link_encode(&l);
    assert!(s.starts_with("sshub-invite:1:"));
    assert_eq!(invite::link_parse(&s).unwrap(), l);
    let json = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(&s["sshub-invite:1:".len()..])
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"hub":"hub.example:2222","hub_fp":"{}","hub_device":"0123456789abcdef","genesis":"{}","team":"0102030405060708","approver":"any","invite":"0807060504030201","ssh_seed":"{}"}}"#,
            "ab".repeat(32),
            "cd".repeat(32),
            "ef".repeat(32)
        )
    );
    let mut d = l.clone();
    d.approver = Approver::Device("fedcba9876543210".into());
    let sd = invite::link_encode(&d);
    assert!(String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(&sd["sshub-invite:1:".len()..])
            .unwrap()
    )
    .unwrap()
    .contains(r#""approver":"fedcba9876543210""#));
    assert_eq!(invite::link_parse(&sd).unwrap(), d);
    // hostile strings
    assert!(invite::link_parse(&s.replace("invite:1:", "invite:9:")).is_err());
    assert!(invite::link_parse(&format!("{s}=")).is_err());
    assert!(invite::link_parse("sshub-invite:1:!!").is_err());
    let upper = json.replace(&"ab".repeat(32), &"AB".repeat(32));
    assert!(
        invite::link_parse(&format!("sshub-invite:1:{}", URL_SAFE_NO_PAD.encode(upper))).is_err()
    );
    let extra = json.replace("\"ssh_seed\"", "\"x\":1,\"ssh_seed\"");
    assert!(
        invite::link_parse(&format!("sshub-invite:1:{}", URL_SAFE_NO_PAD.encode(extra))).is_err()
    );
    let spaced = json.replace(",\"hub_fp\"", ", \"hub_fp\"");
    assert!(
        invite::link_parse(&format!(
            "sshub-invite:1:{}",
            URL_SAFE_NO_PAD.encode(spaced)
        ))
        .is_err(),
        "not canonical"
    );
}

#[test]
fn invite_create_signs_a_24h_invite_and_the_link_pins_the_hub() {
    let t = make_team();
    let at = now();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, at);
    assert_eq!(row.expiry, at + 24 * 3600);
    assert_eq!(row.label, "maria");
    assert_eq!(row.role, Role::Writer);
    assert_eq!(row.state, "open");
    assert_eq!(
        row.spaces,
        vec![t.share],
        "no space given: every space of the team"
    );
    assert_eq!(
        row.ssh_pub,
        agent::identity_from_seed(&link.ssh_seed)
            .public()
            .ed25519_pub
    );
    assert_eq!(link.hub_fp, t.claim.hub_fp);
    assert_eq!(link.hub_device, t.claim.hub_device);
    assert_eq!(
        link.genesis,
        bootstrap::genesis_hash(&roster_of(&t.owner, &t.team)).unwrap()
    );
    assert!(invite::live(&row, at + 24 * 3600 - 1));
    assert!(
        !invite::live(&row, at + 24 * 3600),
        "expired at the 24 h mark"
    );
    assert!(
        invite::approvable_by(&row, "0000000000000000"),
        "any approver"
    );
    // a role the invite cannot give, and an empty label, are refused before signing
    let me = |role, label| {
        invite::invite_create_local(
            &t.owner.paths,
            &t.owner.pw,
            &t.team,
            label,
            role,
            &[],
            Approver::Any,
            None,
            at,
        )
    };
    assert!(me(Role::Owner, "x").is_err());
    assert!(me(Role::Relay, "x").is_err());
    assert!(me(Role::Reader, "  ").is_err());
    // only an admin may invite
    let w = pc();
    let wid = domain::identity(&w.paths, &w.pw, &t.team).unwrap();
    let (_, writer_row) = mk_invite(&t, "wally", Role::Writer, at);
    let aid = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    join::approve_member(
        &t.owner.paths,
        &aid,
        &t.team,
        &writer_row,
        &wid.public(),
        "wally",
    )
    .unwrap();
    bootstrap::ingest_ordered(
        &roster_of(&w, &t.team),
        bootstrap::roster_ops(&roster_of(&t.owner, &t.team)).unwrap(),
    )
    .unwrap();
    let e = invite::invite_create_local(
        &w.paths,
        &w.pw,
        &t.team,
        "z",
        Role::Reader,
        &[],
        Approver::Any,
        None,
        at,
    )
    .unwrap_err();
    assert!(e.to_string().contains("only admins can invite"), "{e}");
}

// ---- the join protocol ----

#[test]
fn join_roundtrip_adds_the_member_and_hands_over_the_baseline() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let j = pc();
    let typing = right("maria");
    let o = std_opts(&t, &typing);
    let r = pipe_run(&t, &link, &row, &j, o);
    let approved = r.admin.unwrap();
    let JoinOutcome::Joined { team, spaces } = r.joiner.unwrap() else {
        panic!("not joined")
    };
    assert_eq!(team, t.team);
    assert_eq!(spaces, vec![(t.share, "main".to_string(), 0)]);
    assert_eq!(r.replies, vec!["done:ok"]);
    let jdev = domain::identity(&j.paths, &j.pw, &t.team)
        .unwrap()
        .public()
        .device_id();
    assert_eq!(approved.device, jdev);
    assert_eq!(
        is_active(&t.owner, &t.team, &jdev),
        Some(Role::Writer),
        "admin's roster"
    );
    assert_eq!(
        is_active(&j, &t.team, &jdev),
        Some(Role::Writer),
        "joiner verified the chain and holds it"
    );
    let ops = bootstrap::roster_ops(&roster_of(&t.owner, &t.team)).unwrap();
    assert!(ops.iter().any(|o| matches!(&o.body, OpBody::Team(TeamOp::MemberAdd { name, role: Role::Writer, invite: Some(i), .. })
        if name == "maria" && *i == link.invite)), "the typed label is the member's name");
    assert_eq!(
        roster::invite(&roster_of(&t.owner, &t.team), &link.invite)
            .unwrap()
            .unwrap()
            .state,
        "used"
    );
    // the joiner has the share's database ready for its first round
    assert!(domain::list(&j.paths, &t.team)
        .unwrap()
        .iter()
        .any(|(d, k)| *d == t.share && matches!(k, DomainKind::Share)));
    // and the words the typed text matched were the ones on the joiner's screen
    assert_eq!(r.words.split('-').count(), 4);
}

#[test]
fn join_aborts_without_both_screen_bits() {
    let t = make_team();
    let before = op_count(&t.owner, &t.team);
    let msg = join::NO_SCREEN;

    // the joiner has no screen: the admin aborts, approves nothing, the joiner is told why
    let (link, row) = mk_invite(&t, "a", Role::Writer, now());
    let before_inv = op_count(&t.owner, &t.team);
    let j = pc();
    let typing = right("a");
    let mut o = std_opts(&t, &typing);
    o.joiner_screen = false;
    let r = pipe_run(&t, &link, &row, &j, o);
    assert_eq!(r.admin.unwrap_err().to_string(), msg);
    assert!(matches!(r.joiner.unwrap(), JoinOutcome::Refused(m) if m == msg));
    assert_eq!(op_count(&t.owner, &t.team), before_inv, "no MemberAdd");

    // the admin has no screen (the e2e hook): the joiner is told and aborts
    let (link, row) = mk_invite(&t, "b", Role::Writer, now());
    let before_inv = op_count(&t.owner, &t.team);
    let j = pc();
    let typing = right("b");
    let mut o = std_opts(&t, &typing);
    o.admin_screen = false;
    let r = pipe_run(&t, &link, &row, &j, o);
    assert_eq!(r.admin.unwrap_err().to_string(), msg);
    assert!(matches!(r.joiner.unwrap(), JoinOutcome::Refused(m) if m == msg));
    assert_eq!(op_count(&t.owner, &t.team), before_inv);
    assert!(op_count(&t.owner, &t.team) > before);

    // a hostile admin that signs its confirm with screen=false: the joiner aborts on its own
    let (link, _row) = mk_invite(&t, "c", Role::Writer, now());
    let j = pc();
    let jid = domain::identity(&j.paths, &j.pw, &t.team).unwrap();
    let (mut cj, mut ca) = pipe_pair();
    let forger = DeviceIdentity::generate();
    let out = std::thread::scope(|s| {
        s.spawn(|| {
            let hello: JoinMsg = bootstrap::recv_first_msg(&mut ca).unwrap();
            assert!(matches!(hello, JoinMsg::Hello { .. }));
            let me = Party::new(&forger, "admin", true);
            bootstrap::send_msg(
                &mut ca,
                &JoinMsg::Commit {
                    commit: me.commit(RESPONDER),
                },
            )
            .unwrap();
            let JoinMsg::Commit { .. } = bootstrap::recv_msg(&mut ca).unwrap() else {
                panic!()
            };
            bootstrap::send_msg(
                &mut ca,
                &JoinMsg::Reveal {
                    reveal: me.reveal.clone(),
                    more: false,
                },
            )
            .unwrap();
            let JoinMsg::Reveal { reveal: jr, .. } = bootstrap::recv_msg(&mut ca).unwrap() else {
                panic!()
            };
            let JoinMsg::Confirm { .. } = bootstrap::recv_msg(&mut ca).unwrap() else {
                panic!()
            };
            let th = transcript_hash(&jr, &me.reveal);
            let sig = forger.sign(&terminal_confirm_message(RESPONDER, true, &th, false));
            bootstrap::send_msg(
                &mut ca,
                &JoinMsg::Confirm {
                    confirm: Confirm {
                        ok: true,
                        screen: false,
                        sig,
                    },
                    more: true,
                },
            )
            .unwrap();
            // a joiner that kept going would now receive roster frames; it must not
            let _ = ca;
        });
        let cx = JoinerCtx {
            link: &link,
            id: &jid,
            name: "j",
            screen: true,
        };
        join::joiner_session(&mut cj, &cx, &mut |_| {}, &mut |_| {
            panic!("must not be reached")
        })
        .unwrap()
    });
    assert!(matches!(out, JoinOutcome::Refused(m) if m == msg));
}

#[cfg(feature = "e2e-hooks")]
#[test]
fn join_screen_hook_aborts_other_side() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "h", Role::Writer, now());
    let before = op_count(&t.owner, &t.team);
    assert!(join::own_screen(), "no hook: a person is at the screen");
    // SAFETY: tests of this feature set the variable in this one test and remove it before returning.
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("SSHUB_E2E_JOIN_SCREEN", "0");
    }
    let screen = join::own_screen();
    #[allow(unused_unsafe)]
    unsafe {
        std::env::remove_var("SSHUB_E2E_JOIN_SCREEN");
    }
    assert!(!screen, "the hook reports screen=false");
    let j = pc();
    let typing = right("h");
    let mut o = std_opts(&t, &typing);
    o.joiner_screen = screen;
    let r = pipe_run(&t, &link, &row, &j, o);
    assert_eq!(
        r.admin.unwrap_err().to_string(),
        "Can't join: the other computer did not confirm that its screen was checked"
    );
    assert!(
        matches!(r.joiner.unwrap(), JoinOutcome::Refused(m) if m.starts_with("Can't join: the other computer"))
    );
    assert_eq!(op_count(&t.owner, &t.team), before);
}

#[test]
fn join_words_change_with_team_invite_or_hub_fp() {
    let team = DomainId([1; 8]);
    let inv = DomainId([2; 8]);
    let fp = [3u8; 32];
    let th = [4u8; 32];
    let base = join::join_words(&team, &inv, &fp, &th);
    // the documented formula, spelled out independently
    let mut h = blake3::Hasher::new();
    h.update(b"sshub/team/join/v1");
    h.update(&team.0);
    h.update(&inv.0);
    h.update(&fp);
    h.update(&th);
    assert_eq!(
        base,
        crate::sync::crypto::sas_words(h.finalize().as_bytes())
    );
    assert_eq!(base.split('-').count(), 4);
    assert_ne!(base, join::join_words(&DomainId([9; 8]), &inv, &fp, &th));
    assert_ne!(base, join::join_words(&team, &DomainId([9; 8]), &fp, &th));
    assert_ne!(base, join::join_words(&team, &inv, &[9u8; 32], &th));
    assert_ne!(base, join::join_words(&team, &inv, &fp, &[9u8; 32]));
    assert_eq!(
        join::normalize_words(" Alpha  BRAVO-charlie\tdelta "),
        "alpha-bravo-charlie-delta"
    );

    // end to end: a Hub that swapped the host key, or a link for another invite or team, gives the joiner
    // other words than the admin computes, so the typed words never match and nothing is approved
    for case in 0..3 {
        let t = make_team();
        let (link, row) = mk_invite(&t, "m", Role::Writer, now());
        let before = op_count(&t.owner, &t.team);
        let mut jl = link.clone();
        let mut admin_fp = t.claim.hub_fp;
        match case {
            0 => admin_fp[0] ^= 1,
            1 => jl.invite = DomainId([0xee; 8]),
            _ => jl.team = DomainId([0xdd; 8]),
        }
        let j = pc();
        let typing = |w: &str| vec![("m".to_string(), w.to_string()); 3];
        let r = pipe_run(
            &t,
            &jl,
            &row,
            &j,
            Opts {
                joiner_screen: true,
                admin_screen: true,
                admin_hub_fp: admin_fp,
                typing: &typing,
                before_typing: &nothing,
            },
        );
        assert_eq!(
            r.replies,
            vec!["wrong:2", "wrong:1", "wrong:0", "done:err"],
            "case {case}"
        );
        assert!(r.admin.is_err());
        assert!(matches!(r.joiner.unwrap(), JoinOutcome::Refused(_)));
        assert_eq!(
            op_count(&t.owner, &t.team),
            before,
            "case {case}: nothing approved"
        );
    }
}

#[test]
fn join_words_three_attempts() {
    // three misses end the session and approve nothing
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let before = op_count(&t.owner, &t.team);
    let j = pc();
    let typing = |_: &str| vec![("maria".to_string(), "wrong words typed here".to_string()); 3];
    let r = pipe_run(
        &t,
        &link,
        &row,
        &j,
        Opts {
            joiner_screen: true,
            admin_screen: true,
            admin_hub_fp: t.claim.hub_fp,
            typing: &typing,
            before_typing: &nothing,
        },
    );
    assert_eq!(r.replies, vec!["wrong:2", "wrong:1", "wrong:0", "done:err"]);
    assert!(r
        .admin
        .unwrap_err()
        .to_string()
        .contains("too many wrong tries"));
    assert!(
        matches!(r.joiner.unwrap(), JoinOutcome::Refused(m) if m.contains("too many wrong tries"))
    );
    assert_eq!(op_count(&t.owner, &t.team), before);

    // a typo and a wrong label are tries too; the right third one still approves
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let j = pc();
    let typing = |w: &str| {
        vec![
            ("maria".to_string(), "wrong words typed here".to_string()),
            ("someone else".to_string(), w.to_string()),
            ("  MARIA ".to_string(), w.replace('-', " ")),
        ]
    };
    let r = pipe_run(
        &t,
        &link,
        &row,
        &j,
        Opts {
            joiner_screen: true,
            admin_screen: true,
            admin_hub_fp: t.claim.hub_fp,
            typing: &typing,
            before_typing: &nothing,
        },
    );
    assert_eq!(r.replies, vec!["wrong:2", "wrong:1", "done:ok"]);
    r.admin.unwrap();
    assert!(matches!(r.joiner.unwrap(), JoinOutcome::Joined { .. }));
}

#[test]
fn join_approve_error_kinds() {
    let t = make_team();
    let team = t.team;
    let approve = |inv: &InviteId, words: &str| {
        join::join_approve(&t.owner.paths, &t.owner.pw, &team, inv, "maria", words)
    };
    let kind = |e: anyhow::Error| e.downcast::<JoinError>().expect("a typed JoinError");

    // nobody is waiting: unknown invite, and a live invite with no parked joiner
    assert_eq!(
        kind(approve(&DomainId([0x11; 8]), "a b c d").unwrap_err()),
        JoinError::NobodyWaiting
    );
    let (live, _) = mk_invite(&t, "maria", Role::Writer, now());
    let e = kind(approve(&live.invite, "a b c d").unwrap_err());
    assert_eq!(e, JoinError::NobodyWaiting);
    assert_eq!(e.to_string(), "no one is waiting on this invite");

    // expired
    let (old, _) = mk_invite(&t, "old", Role::Writer, now() - 2 * 24 * 3600);
    let e = kind(approve(&old.invite, "a b c d").unwrap_err());
    assert_eq!(e, JoinError::Expired);
    assert_eq!(e.to_string(), "the invite has expired");

    // wrong words: a parked session answers; two attempts left, then none, and the slot is cleared
    let (gate, _hello) = join::park_gate(&team, &live.invite);
    let session = std::thread::spawn(move || {
        for left in [2u32, 0] {
            let d = gate.decision.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(d.label, "maria");
            gate.reply.send(Reply::WrongWords { left }).unwrap();
        }
    });
    let e = kind(approve(&live.invite, "x y z w").unwrap_err());
    assert_eq!(e, JoinError::WrongWords { left: 2 });
    assert_eq!(e.to_string(), "the words do not match (2 attempts left)");
    let e = kind(approve(&live.invite, "x y z w").unwrap_err());
    assert_eq!(e, JoinError::WrongWords { left: 0 });
    session.join().unwrap();
    assert_eq!(
        kind(approve(&live.invite, "x y z w").unwrap_err()),
        JoinError::NobodyWaiting,
        "slot cleared"
    );

    // already used: a real join consumed it
    let (link, row) = mk_invite(&t, "maria", Role::Reader, now());
    let j = pc();
    let typing = right("maria");
    let o = std_opts(&t, &typing);
    let r = pipe_run(&t, &link, &row, &j, o);
    r.admin.unwrap();
    let e = kind(approve(&link.invite, "a b c d").unwrap_err());
    assert_eq!(e, JoinError::AlreadyUsed);
    assert_eq!(e.to_string(), "this invite was already used");
}

#[test]
fn join_request_leaves_nothing_behind_when_it_cannot_start() {
    let t = make_team();
    let (mut link, _) = mk_invite(&t, "m", Role::Writer, now());
    link.hub = "127.0.0.1:1".into();
    let j = pc();
    let e = join::join_request(&j.paths, &j.pw, &link, &mut |_| {
        panic!("no words without a Hub")
    })
    .unwrap_err();
    assert!(!e.to_string().is_empty());
    assert!(
        !domain::team_dir(&j.paths, &t.team).exists(),
        "team directory removed"
    );
    assert!(
        j.pw.get(&format!("team-key:{}", t.team.hex()))
            .unwrap()
            .is_none(),
        "key entry removed"
    );
    // a computer that already has the team is refused up front
    let dir = domain::team_dir(&t.owner.paths, &t.team);
    assert!(dir.exists());
    let e = join::join_request(&t.owner.paths, &t.owner.pw, &link, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("already has that team"), "{e}");
    assert!(
        dir.exists(),
        "an existing team is never removed by a refused join"
    );
}

#[test]
fn pending_joins_is_empty_for_non_admins_and_without_open_invites() {
    let t = make_team();
    // a reader holds the roster but may not approve
    let (_, reader_inv) = mk_invite(&t, "rita", Role::Reader, now());
    let r = pc();
    let rid = domain::identity(&r.paths, &r.pw, &t.team).unwrap();
    let aid = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    join::approve_member(
        &t.owner.paths,
        &aid,
        &t.team,
        &reader_inv,
        &rid.public(),
        "rita",
    )
    .unwrap();
    bootstrap::ingest_ordered(
        &roster_of(&r, &t.team),
        bootstrap::roster_ops(&roster_of(&t.owner, &t.team)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        is_active(&r, &t.team, &rid.public().device_id()),
        Some(Role::Reader)
    );
    assert!(join::pending_joins(&r.paths, &r.pw, &t.team)
        .unwrap()
        .is_empty());
    // the owner with only an expired invite has nobody to dial for
    let t2 = make_team();
    mk_invite(&t2, "old", Role::Writer, now() - 3 * 24 * 3600);
    assert!(join::pending_joins(&t2.owner.paths, &t2.owner.pw, &t2.team)
        .unwrap()
        .is_empty());
}

// ---- the authority rules the join relies on (lane A's function, exercised through roster::append) ----

fn member_add(
    store: &LauncherStore,
    signer: &DeviceIdentity,
    team: &TeamId,
    inv: &roster::InviteRow,
    who: &DevicePublic,
    role: Role,
    spaces: Vec<ShareId>,
) -> anyhow::Result<Op> {
    let basis = invite::signer_basis(store, &signer.public().device_id())?;
    let member: MemberId = bootstrap::member_id_of(team, &who.ed25519_pub);
    roster::append(
        store,
        signer,
        OpBody::Team(TeamOp::MemberAdd {
            member,
            device: who.clone(),
            name: "x".into(),
            role,
            invite: Some(inv.invite),
            spaces,
            basis,
        }),
    )
}

#[test]
fn memberadd_outside_invite_is_void() {
    // Depends on lane A: `authority` voids a MemberAdd whose role or spaces exceed the InviteCreate's and a
    // second MemberAdd of the same invite; `roster::append` may refuse such an op or store it void.
    let t = make_team();
    let (_, row) = mk_invite(&t, "m", Role::Writer, now());
    let aid = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    let store = roster_of(&t.owner, &t.team);
    let dev = |_: ()| DeviceIdentity::generate().public();

    let too_much = dev(());
    let _ = member_add(
        &store,
        &aid,
        &t.team,
        &row,
        &too_much,
        Role::Admin,
        row.spaces.clone(),
    );
    assert_eq!(
        is_active(&t.owner, &t.team, &too_much.device_id()),
        None,
        "role above the invite"
    );

    let other_space = dev(());
    let _ = member_add(
        &store,
        &aid,
        &t.team,
        &row,
        &other_space,
        Role::Writer,
        vec![DomainId([0x77; 8])],
    );
    assert_eq!(
        is_active(&t.owner, &t.team, &other_space.device_id()),
        None,
        "space outside the invite"
    );

    let good = dev(());
    member_add(
        &store,
        &aid,
        &t.team,
        &row,
        &good,
        Role::Writer,
        row.spaces.clone(),
    )
    .unwrap();
    assert_eq!(
        is_active(&t.owner, &t.team, &good.device_id()),
        Some(Role::Writer)
    );

    let again = dev(());
    let _ = member_add(
        &store,
        &aid,
        &t.team,
        &row,
        &again,
        Role::Writer,
        row.spaces.clone(),
    );
    // Single use: of two approvals of one invite exactly one stands (the lowest op hash wins, so it
    // need not be the first one appended).
    let standing = [good.device_id(), again.device_id()]
        .iter()
        .filter(|d| is_active(&t.owner, &t.team, d).is_some())
        .count();
    assert_eq!(standing, 1, "an invite is single use");
}

#[test]
fn concurrent_approvals_lowest_hash_wins() {
    // Depends on lane A's single-use rule: two admins approve different joiners of one invite before seeing
    // each other's op; every replica ends with the joiner whose MemberAdd has the lowest op hash.
    let t = make_team();
    let (_, row_x) = mk_invite(&t, "x", Role::Writer, now());
    let (_, row_b) = mk_invite(&t, "bee", Role::Admin, now());
    let aid = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    let b = pc();
    let bid = domain::identity(&b.paths, &b.pw, &t.team).unwrap();
    join::approve_member(&t.owner.paths, &aid, &t.team, &row_b, &bid.public(), "bee").unwrap();
    bootstrap::ingest_ordered(
        &roster_of(&b, &t.team),
        bootstrap::roster_ops(&roster_of(&t.owner, &t.team)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        is_active(&b, &t.team, &bid.public().device_id()),
        Some(Role::Admin)
    );

    let (j1, j2) = (
        DeviceIdentity::generate().public(),
        DeviceIdentity::generate().public(),
    );
    let sa = roster_of(&t.owner, &t.team);
    let sb = roster_of(&b, &t.team);
    let op_a = member_add(
        &sa,
        &aid,
        &t.team,
        &row_x,
        &j1,
        Role::Writer,
        row_x.spaces.clone(),
    )
    .unwrap();
    let op_b = member_add(
        &sb,
        &bid,
        &t.team,
        &row_x,
        &j2,
        Role::Writer,
        row_x.spaces.clone(),
    )
    .unwrap();
    bootstrap::ingest_ordered(&sa, vec![op_b.clone()]).unwrap();
    bootstrap::ingest_ordered(&sb, vec![op_a.clone()]).unwrap();
    let winner = if op_a.hash() < op_b.hash() { &j1 } else { &j2 };
    let loser = if op_a.hash() < op_b.hash() { &j2 } else { &j1 };

    let c = pc();
    bootstrap::ingest_ordered(&roster_of(&c, &t.team), bootstrap::roster_ops(&sa).unwrap())
        .unwrap();
    for (name, p) in [("admin A", &t.owner), ("admin B", &b), ("a replica", &c)] {
        assert_eq!(
            is_active(p, &t.team, &winner.device_id()),
            Some(Role::Writer),
            "{name}: lowest hash joins"
        );
        assert_eq!(
            is_active(p, &t.team, &loser.device_id()),
            None,
            "{name}: the other is void"
        );
    }
}

// ---- the relay mailbox ----

fn conn_pair() -> (Conn, Conn) {
    let (a, b) = UnixStream::pair().unwrap();
    let mk = |s: UnixStream| {
        Conn::new(
            s.try_clone().unwrap(),
            s,
            relay::join_limits(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    (mk(a), mk(b))
}

/// A Hub whose roster is the owner's current one.
fn hub_for(t: &Team) -> Pc {
    let hub = pc();
    let ops = bootstrap::roster_ops(&roster_of(&t.owner, &t.team)).unwrap();
    bootstrap::ingest_ordered(&roster_of(&hub, &t.team), ops).unwrap();
    hub
}

/// One join through the Hub's relay (both ends over socket pairs). Returns the run and the exit codes of
/// the joiner's and the admin's `team-serve`.
fn hub_join(
    t: &Team,
    hub: &Pc,
    link: &InviteLink,
    row: &roster::InviteRow,
    joiner: &Pc,
    typing: &Typing,
    before_typing: &(dyn Fn() + Sync),
) -> (Run, i32, i32) {
    let (jc, mut jh) = conn_pair();
    let (ac, mut ah) = conn_pair();
    let admin_dev = domain::identity(&t.owner.paths, &t.owner.pw, &t.team)
        .unwrap()
        .public()
        .device_id();
    let sock = authkeys::hub_dir(&hub.paths)
        .join("relay")
        .join(format!("{}.sock", link.invite.hex()));
    std::thread::scope(|s| {
        let hj = s.spawn(|| relay::serve_joiner(&hub.paths, &link.invite, &mut jh).unwrap());
        let ha = s.spawn(|| {
            for _ in 0..500 {
                if sock.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            relay::serve_admin(&hub.paths, &admin_dev, &link.invite, &mut ah).unwrap()
        });
        let run = drive(
            t,
            link,
            row,
            joiner,
            jc,
            ac,
            Opts {
                joiner_screen: true,
                admin_screen: true,
                admin_hub_fp: t.claim.hub_fp,
                typing,
                before_typing,
            },
        );
        (run, hj.join().unwrap(), ha.join().unwrap())
    })
}

fn bye_reason(c: &mut Conn) -> String {
    let v = c.recv().unwrap();
    assert_eq!(v["t"], "bye", "{v}");
    v["reason"].as_str().unwrap().to_string()
}

#[test]
fn join_through_the_relay_completes_and_frees_the_slot() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let j = pc();
    let typing = right("maria");
    let (run, cj, ca) = hub_join(&t, &hub, &link, &row, &j, &typing, &nothing);
    run.admin.unwrap();
    assert!(matches!(run.joiner.unwrap(), JoinOutcome::Joined { .. }));
    assert_eq!((cj, ca), (0, 0));
    let relay_dir = authkeys::hub_dir(&hub.paths).join("relay");
    assert!(
        !relay_dir
            .join(format!("{}.sock", link.invite.hex()))
            .exists(),
        "socket removed"
    );
    // a joiner for an unknown invite is told so
    let (mut c, mut h) = conn_pair();
    assert_eq!(
        relay::serve_joiner(&hub.paths, &DomainId([0x42; 8]), &mut h).unwrap(),
        1
    );
    assert!(bye_reason(&mut c).contains("not valid"));
}

#[test]
fn join_second_admin_session_ignored() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let admin_dev = domain::identity(&t.owner.paths, &t.owner.pw, &t.team)
        .unwrap()
        .public()
        .device_id();
    let j = pc();
    let typing = right("maria");
    let second_seen = Mutex::new(None);
    let second = || {
        // A second admin session dials while the first one is mid-protocol: it finds no slot.
        let (mut c, mut h) = conn_pair();
        let code = relay::serve_admin(&hub.paths, &admin_dev, &link.invite, &mut h).unwrap();
        *second_seen.lock().unwrap() = Some((code, bye_reason(&mut c)));
    };
    let (run, cj, ca) = hub_join(&t, &hub, &link, &row, &j, &typing, &second);
    let (code, why) = second_seen
        .lock()
        .unwrap()
        .take()
        .expect("the second dial ran");
    assert_eq!(code, 1);
    assert!(why.contains("nobody is waiting"), "{why}");
    run.admin.unwrap();
    assert!(
        matches!(run.joiner.unwrap(), JoinOutcome::Joined { .. }),
        "the first session was not disturbed"
    );
    assert_eq!((cj, ca), (0, 0));
    // a non-admin device and a stranger's invite do not get through either
    let (mut c, mut h) = conn_pair();
    assert_eq!(
        relay::serve_admin(
            &hub.paths,
            &"0000000000000000".to_string(),
            &link.invite,
            &mut h
        )
        .unwrap(),
        1
    );
    assert!(bye_reason(&mut c).contains("only admins"));
}

#[test]
fn join_slot_stranger_is_dos_only() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let before = op_count(&t.owner, &t.team);

    // A stranger with the link takes the slot. While it sits there, the real joiner gets "slot taken".
    let stranger = pc();
    let slot_taken = Mutex::new(None);
    let real_tries = || {
        let (mut c, mut h) = conn_pair();
        let code = relay::serve_joiner(&hub.paths, &link.invite, &mut h).unwrap();
        *slot_taken.lock().unwrap() = Some((code, bye_reason(&mut c)));
    };
    // Nobody the admin knows read these words to him: whatever he types does not match.
    let typing = |_: &str| vec![("maria".to_string(), "not the words".to_string()); 3];
    let (run, _, _) = hub_join(&t, &hub, &link, &row, &stranger, &typing, &real_tries);
    assert_eq!(
        slot_taken.lock().unwrap().take().unwrap(),
        (1, "slot taken".to_string())
    );
    assert!(run.admin.is_err());
    assert!(matches!(run.joiner.unwrap(), JoinOutcome::Refused(_)));
    assert_eq!(
        op_count(&t.owner, &t.team),
        before,
        "a stranger in the slot costs time, not a member"
    );
    let sdev = domain::identity(&stranger.paths, &stranger.pw, &t.team)
        .unwrap()
        .public()
        .device_id();
    assert_eq!(is_active(&t.owner, &t.team, &sdev), None);

    // The slot is free again; the real joiner, whom the admin does confirm, gets in.
    let real = pc();
    let typing = right("maria");
    let (run, cj, ca) = hub_join(&t, &hub, &link, &row, &real, &typing, &nothing);
    run.admin.unwrap();
    assert!(matches!(run.joiner.unwrap(), JoinOutcome::Joined { .. }));
    assert_eq!((cj, ca), (0, 0));
    let rdev = domain::identity(&real.paths, &real.pw, &t.team)
        .unwrap()
        .public()
        .device_id();
    assert_eq!(is_active(&t.owner, &t.team, &rdev), Some(Role::Writer));
    assert_eq!(is_active(&t.owner, &t.team, &sdev), None);
}

#[test]
fn claim_error_separates_unreachable_hub_from_claim_answers() {
    let map = |t: &str| {
        format!(
            "{:#}",
            bootstrap::map_claim_error("hub.test:2222", anyhow::anyhow!("{t}"))
        )
    };
    // an ssh failure is about the Hub, with the ssh reason, and never says the claim was used
    let down = map("offline: spawn ssh: boom | exit Some(255)");
    assert!(
        down.contains("hub.test:2222 could not be reached") && down.contains("spawn ssh: boom"),
        "{down}"
    );
    assert!(
        !down.contains("exit Some") && !down.contains("offline:"),
        "{down}"
    );
    // the joiner's own line: no status prefix, no child exit code, ssh's word kept
    let closed = bootstrap::hub_unreachable(
        "hub.test:2222",
        &crate::sync::client::TransportError::Offline(
            "the peer closed the connection | ssh stderr: Connection closed | exit None".into(),
        ),
    );
    assert_eq!(
        closed,
        "the Hub at hub.test:2222 could not be reached (the peer closed the connection; ssh said: Connection closed)"
    );
    let refused = map("offline: unexpected eof | ssh stderr: hub@h: Permission denied (publickey). | exit Some(255)");
    assert!(
        refused.contains("refused the claim's key") && refused.contains("Permission denied"),
        "{refused}"
    );
    assert!(!down.contains("already used") && !refused.contains("already used"));
    // the Hub's own answers keep their meaning
    assert!(map(bootstrap::DOOR_CLOSED).contains("this Hub already has a team"));
    assert!(
        map("Can't claim: the claim string is not valid for this Hub.")
            .contains("not valid for this Hub")
    );
}

// ---- three tries across admin processes ---------------------------------------------------------

enum AdminOut {
    Wrong(u32),
    Approved,
    Failed,
}

/// One admin process: dials the Hub's relay, runs its session, types `right` words or wrong ones, and (after
/// a wrong try) vanishes like a one-shot `team approve` that exits: its ssh connection is closed, no goodbye.
fn admin_attempt(
    t: &Team,
    hub: &Pc,
    link: &InviteLink,
    row: &roster::InviteRow,
    words_rx: &std::sync::mpsc::Receiver<String>,
    right: bool,
) -> AdminOut {
    let admin_id = domain::identity(&t.owner.paths, &t.owner.pw, &t.team).unwrap();
    let admin_dev = admin_id.public().device_id();
    let (a, b) = UnixStream::pair().unwrap();
    let ctl = a.try_clone().unwrap();
    let mk = |s: UnixStream| {
        Conn::new(
            s.try_clone().unwrap(),
            s,
            relay::join_limits(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    let (mut ac, mut ah) = (mk(a), mk(b));
    let (hello_tx, _hello_rx) = channel();
    let (dec_tx, dec_rx) = channel();
    let (rep_tx, rep_rx) = channel();
    let gate = join::Gate {
        hello: hello_tx,
        decision: dec_rx,
        reply: rep_tx,
    };
    let sock = authkeys::hub_dir(&hub.paths)
        .join("relay")
        .join(format!("{}.sock", link.invite.hex()));
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..500 {
                if sock.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = relay::serve_admin(&hub.paths, &admin_dev, &link.invite, &mut ah);
        });
        let admin_ref = &admin_id;
        let session = s.spawn(move || {
            let cx = join::AdminCtx {
                team: t.team,
                invite: row,
                hub_fp: t.claim.hub_fp,
                id: admin_ref,
                screen: true,
            };
            join::admin_session(&mut ac, &cx, &gate, Duration::from_secs(20), &mut |j, n| {
                join::approve_member(&t.owner.paths, admin_ref, &t.team, row, j, n)
            })
        });
        let words = words_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let typed = if right {
            words.replace('-', " ")
        } else {
            "wrong wrong wrong wrong".to_string()
        };
        dec_tx
            .send(join::Decision {
                label: row.label.clone(),
                typed,
            })
            .unwrap();
        let out = match rep_rx.recv_timeout(Duration::from_secs(20)).unwrap() {
            join::Reply::WrongWords { left } => AdminOut::Wrong(left),
            join::Reply::Done(Ok(_)) => AdminOut::Approved,
            join::Reply::Done(Err(e)) => {
                eprintln!("admin session failed: {e}");
                AdminOut::Failed
            }
        };
        if matches!(out, AdminOut::Wrong(_)) {
            // the process ends: its connection closes, nothing more is said
            let _ = ctl.shutdown(std::net::Shutdown::Both);
        }
        let _ = session.join();
        out
    })
}

/// A joiner dialled into the Hub's relay for a whole join: returns the channel of its words and, once it
/// ends, its outcome and the exit code of the Hub's `team-serve` for it.
fn with_joiner<R>(
    t: &Team,
    hub: &Pc,
    link: &InviteLink,
    joiner: &Pc,
    f: impl FnOnce(&std::sync::mpsc::Receiver<String>) -> R,
) -> (R, anyhow::Result<JoinOutcome>, i32) {
    // The joiner's end is closed for real when it finishes (as its process ending closes ssh's pipes):
    // a dropped `Conn` keeps its reader thread, and with it the socket, open.
    let (a, b) = UnixStream::pair().unwrap();
    let ctl = a.try_clone().unwrap();
    let mk = |s: UnixStream| {
        Conn::new(
            s.try_clone().unwrap(),
            s,
            relay::join_limits(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    let (mut jc, mut jh) = (mk(a), mk(b));
    let jid = domain::identity(&joiner.paths, &joiner.pw, &link.team).unwrap();
    let me = jid.public();
    let (words_tx, words_rx) = channel::<String>();
    let _ = t;
    std::thread::scope(|s| {
        let hj = s.spawn(|| relay::serve_joiner(&hub.paths, &link.invite, &mut jh).unwrap());
        let jt = s.spawn(move || {
            let cx = JoinerCtx {
                link,
                id: &jid,
                name: "joes-laptop",
                screen: true,
            };
            let r = join::joiner_session(
                &mut jc,
                &cx,
                &mut |w| {
                    let _ = words_tx.send(w.to_string());
                },
                &mut |r| join::finish_join(&joiner.paths, link, &me, r),
            );
            let _ = ctl.shutdown(std::net::Shutdown::Both);
            drop(jc);
            r
        });
        let out = f(&words_rx);
        let joined = jt.join().unwrap();
        (out, joined, hj.join().unwrap())
    })
}

#[test]
fn wrong_words_leave_the_joiner_waiting_for_the_next_admin_process() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let j = pc();
    let (outs, joined, code) = with_joiner(&t, &hub, &link, &j, |words| {
        // two one-shot admin processes type wrong words: the joiner is still there each time
        let a = admin_attempt(&t, &hub, &link, &row, words, false);
        let b = admin_attempt(&t, &hub, &link, &row, words, false);
        // the third finds it, with fresh words, and the right ones are accepted
        let c = admin_attempt(&t, &hub, &link, &row, words, true);
        (a, b, c)
    });
    assert!(matches!(outs.0, AdminOut::Wrong(2)));
    assert!(matches!(outs.1, AdminOut::Wrong(1)));
    assert!(
        matches!(outs.2, AdminOut::Approved),
        "the third try: right words"
    );
    assert!(matches!(joined.unwrap(), JoinOutcome::Joined { .. }));
    assert_eq!(code, 0);
}

#[test]
fn three_wrong_tries_end_the_joiner_and_clear_the_slot() {
    let t = make_team();
    let (link, row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let j = pc();
    let (outs, joined, code) = with_joiner(&t, &hub, &link, &j, |words| {
        let a = admin_attempt(&t, &hub, &link, &row, words, false);
        let b = admin_attempt(&t, &hub, &link, &row, words, false);
        let c = admin_attempt(&t, &hub, &link, &row, words, false);
        (a, b, c)
    });
    assert!(matches!(outs.0, AdminOut::Wrong(2)));
    assert!(matches!(outs.1, AdminOut::Wrong(1)));
    assert!(matches!(outs.2, AdminOut::Wrong(0)));
    match joined.unwrap() {
        JoinOutcome::Refused(why) => assert!(why.contains("too many wrong tries"), "{why}"),
        _ => panic!("the joiner must stop after three tries"),
    }
    assert_eq!(code, 1);
    let sock = authkeys::hub_dir(&hub.paths)
        .join("relay")
        .join(format!("{}.sock", link.invite.hex()));
    assert!(!sock.exists(), "nobody is waiting any more");
}

#[test]
fn a_stale_join_directory_is_not_a_team() {
    let t = make_team();
    let j = pc();
    let (link, _row) = mk_invite(&t, "maria", Role::Writer, now());
    // what a killed join leaves: the team directory with a key and nothing else
    let id = domain::identity(&j.paths, &j.pw, &link.team).unwrap();
    drop(id);
    let dir = domain::team_dir(&j.paths, &link.team);
    assert!(dir.exists());
    // ...is taken back by the next join, which then fails only because no Hub answers here
    let err = join::join_request(&j.paths, &j.pw, &link, &mut |_| {}).unwrap_err();
    assert!(
        !format!("{err:#}").contains("left half done"),
        "a leftover without roster history must not block the join: {err:#}"
    );
    assert!(!dir.exists(), "a failed join leaves nothing");
}

#[test]
fn an_approve_after_the_session_ended_gets_the_reason_it_ended_with() {
    let t = make_team();
    let (link, _row) = mk_invite(&t, "maria", Role::Writer, now());
    // the parked session ended before anybody typed (the joiner's screen check failed)
    let (gate, _hello) = join::park_gate(&t.team, &link.invite);
    gate.reply
        .send(Reply::Done(Err(join::NO_SCREEN.to_string())))
        .unwrap();
    drop(gate);
    let err = join::join_approve(
        &t.owner.paths,
        &t.owner.pw,
        &t.team,
        &link.invite,
        "maria",
        "one two three four",
    )
    .unwrap_err();
    assert_eq!(err.to_string(), join::NO_SCREEN, "not `no one is waiting`");
}

#[test]
fn a_joiner_that_vanishes_while_waiting_for_an_admin_frees_the_slot_at_once() {
    let t = make_team();
    let (link, _row) = mk_invite(&t, "maria", Role::Writer, now());
    let hub = hub_for(&t);
    let sock = authkeys::hub_dir(&hub.paths)
        .join("relay")
        .join(format!("{}.sock", link.invite.hex()));
    let mk = |s: UnixStream| {
        Conn::new(
            s.try_clone().unwrap(),
            s,
            relay::join_limits(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    let (a, b) = UnixStream::pair().unwrap();
    let ctl = a.try_clone().unwrap();
    let (mut jc, mut jh) = (mk(a), mk(b));
    let (done_tx, done_rx) = channel();
    std::thread::scope(|s| {
        let invite = link.invite;
        let hubp = &hub.paths;
        s.spawn(move || {
            let code = relay::serve_joiner(hubp, &invite, &mut jh).unwrap();
            let _ = done_tx.send(code);
        });
        bootstrap::send_msg(
            &mut jc,
            &JoinMsg::Hello {
                name: "joes-laptop".into(),
                tries: 0,
            },
        )
        .unwrap();
        for _ in 0..500 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sock.exists(), "the Hub is waiting for an admin");
        // the joiner's process ends while nobody has come
        let _ = ctl.shutdown(std::net::Shutdown::Both);
        drop(jc);
        let code = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("serve_joiner returns when the joiner is gone, not after the 600 s wait");
        assert_eq!(code, 1);
    });
    assert!(!sock.exists(), "the slot socket went with it");

    // the slot is free: a new join of the same invite is not `slot taken`
    let (a2, b2) = UnixStream::pair().unwrap();
    let ctl2 = a2.try_clone().unwrap();
    let (mut jc2, mut jh2) = (mk(a2), mk(b2));
    std::thread::scope(|s| {
        let invite = link.invite;
        let hubp = &hub.paths;
        let second = s.spawn(move || relay::serve_joiner(hubp, &invite, &mut jh2).unwrap());
        bootstrap::send_msg(
            &mut jc2,
            &JoinMsg::Hello {
                name: "again".into(),
                tries: 0,
            },
        )
        .unwrap();
        for _ in 0..500 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sock.exists(), "the second join took the slot");
        let _ = ctl2.shutdown(std::net::Shutdown::Both);
        drop(jc2);
        second.join().unwrap();
    });
}
