//! Lane H1 tests: renderer, goodbye, grammar, admission, quota, seen records, backup and restore,
//! and two real Hub processes on one domain database.
//!
//! The fixture builds a real team through the authority path (`roster::append` of real ops) and
//! runs real rounds between in-memory pipes: client side `run_round_in`, Hub side `serve_domain`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use sshub_sync_proto::team::ids;
use sshub_sync_proto::team::{
    Approver, CredsMode, Cut, Dev, DomainId, GrantRef, HistoryMode, HubRef, InviteId, Preset, Role,
    ShareId, ShareMember, TeamId, TeamOp, TEAM_FORMAT,
};

use crate::app::tests::MemoryPasswordStore;
use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{HostFields, IngestOutcome, Op, OpBody};
use crate::sync::protocol::tests::pipe_pair;
use crate::sync::protocol::{
    run_round_in, RoundDomain, RoundSummary, SeenHeadRef, SeenSink, SyncLink,
};
use crate::team::goodbye::{self, clean_name};
use crate::team::hub::{
    self, admit, parse_original_command, parse_serve_args, route, serve_domain, Admit, Allow, Cmd,
    LineGuard, Mode, Route,
};
use crate::team::roster::{self, CutRow};
use crate::team::{authkeys, bootstrap, domain, quota, seen};

// ---- fixture ---------------------------------------------------------------------------------

fn paths_at(root: &Path) -> ProfilePaths {
    std::fs::create_dir_all(root).unwrap();
    ProfilePaths {
        data_root: root.to_path_buf(),
        id: "p1".into(),
        name: "test".into(),
        root: root.to_path_buf(),
        config_file: root.join("config.toml"),
        ssh_config: root.join("ssh_config"),
        compat: false,
    }
}

fn did(id: &DeviceIdentity) -> String {
    id.public().device_id()
}

fn hex16(b: u8) -> String {
    format!("{b:02x}").repeat(8)
}

fn invite_op(
    os: &LauncherStore,
    owner: &DeviceIdentity,
    gref: &GrantRef,
    inv: InviteId,
    key: [u8; 32],
    label: &str,
) {
    roster::append(
        os,
        owner,
        OpBody::Team(TeamOp::InviteCreate {
            invite: inv,
            approver: Approver::Any,
            role: Role::Writer,
            spaces: vec![],
            for_member: None,
            expiry: crate::store::now_ts() + 86_400,
            ssh_pub: key,
            label: label.into(),
            basis: gref.clone(),
        }),
    )
    .unwrap();
}

/// An invite by the owner, then the owner approves a new writer with it.
fn add_member(
    os: &LauncherStore,
    owner: &DeviceIdentity,
    gref: &GrantRef,
    team: &TeamId,
    tag: u8,
    name: &str,
) -> DeviceIdentity {
    let dev = DeviceIdentity::generate();
    let inv = DomainId([tag; 8]);
    invite_op(os, owner, gref, inv, [tag; 32], name);
    roster::append(
        os,
        owner,
        OpBody::Team(TeamOp::MemberAdd {
            member: ids::member_id(team, &dev.public().ed25519_pub),
            device: dev.public(),
            name: name.into(),
            role: Role::Writer,
            invite: Some(inv),
            spaces: vec![],
            basis: gref.clone(),
        }),
    )
    .unwrap();
    dev
}

fn first_op_ref(s: &LauncherStore, dev: &str) -> GrantRef {
    let h: Vec<u8> = s
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT op_hash FROM sync_ops WHERE device_id = ?1 AND seq = 1",
                [dev],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    GrantRef {
        op: h.try_into().unwrap(),
        device: dev.to_string(),
    }
}

fn op_hashes(s: &LauncherStore) -> BTreeSet<Vec<u8>> {
    s.with_conn(|c| {
        let mut st = c.prepare("SELECT op_hash FROM sync_ops")?;
        let rows = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows)
    })
    .unwrap()
}

fn op_count(s: &LauncherStore) -> i64 {
    s.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_ops", [], |r| r.get(0))?))
        .unwrap()
}

fn pair_rows(s: &LauncherStore) -> i64 {
    s.with_conn(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM sync_meta WHERE key LIKE 'pair:%'",
            [],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

/// One real round: the client over `run_round_in`, the Hub over `serve_domain`, joined by a pipe.
fn round_with(
    hub: &ProfilePaths,
    hub_id: &DeviceIdentity,
    id: &DeviceIdentity,
    store: &LauncherStore,
    dom: DomainId,
    kind: DomainKind,
) -> (anyhow::Result<RoundSummary>, anyhow::Result<bool>) {
    let (mut a, mut b) = pipe_pair();
    let hub_dev = did(hub_id);
    let me = did(id);
    std::thread::scope(|s| {
        let served = s.spawn(|| serve_domain(hub, hub_id, &me, &dom, &mut b));
        let cdom = RoundDomain {
            id: dom,
            kind,
            team_format: TEAM_FORMAT,
            min_format: 1,
            seen: None,
            accept_revoked_peer: None,
        };
        let client = run_round_in(&mut a, store, id, &hub_dev, &cdom);
        drop(a);
        (client, served.join().unwrap())
    })
}

struct Fx {
    _dir: tempfile::TempDir,
    hub: ProfilePaths,
    pw: MemoryPasswordStore,
    hub_id: DeviceIdentity,
    owner: DeviceIdentity,
    owner_paths: ProfilePaths,
    writer: DeviceIdentity,
    writer_paths: ProfilePaths,
    team: TeamId,
    gref: GrantRef,
    share_a: ShareId,
    share_b: ShareId,
}

impl Fx {
    /// A team with an owner and one writer, a space A holding both, a space B holding only the
    /// owner, the genesis stored on the Hub (what the claim door does).
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hub = paths_at(&dir.path().join("hub"));
        let owner_paths = paths_at(&dir.path().join("owner"));
        let writer_paths = paths_at(&dir.path().join("writer"));
        let pw = MemoryPasswordStore::default();
        let hub_id = domain::hub_identity(&hub, &pw).unwrap();
        let owner = DeviceIdentity::generate();
        let opub = owner.public();
        let nonce = [1u8; 16];
        let team = ids::team_id(&opub.ed25519_pub, &nonce);
        let os = domain::open(&owner_paths, &team, &team, DomainKind::Roster).unwrap();
        let genesis = roster::append(
            &os,
            &owner,
            OpBody::Team(TeamOp::TeamCreate {
                team,
                nonce,
                name: "Acme".into(),
                preset: Preset::Small,
                k: 1,
                min_format: 1,
                owner: Dev {
                    member: ids::member_id(&team, &opub.ed25519_pub),
                    device: opub.clone(),
                    name: "owner".into(),
                },
                relay: hub_id.public(),
                hub: HubRef {
                    address: "hub.test:2222".into(),
                    ssh_fp: [7; 32],
                    generation: 1,
                    prev: None,
                },
            }),
        )
        .unwrap();
        let gref = GrantRef {
            op: genesis.hash(),
            device: did(&owner),
        };
        let writer = add_member(&os, &owner, &gref, &team, 0x11, "writer");
        let mut shares = Vec::new();
        for (n, name) in [(2u8, "a"), (3u8, "b")] {
            let nonce = [n; 16];
            let share = ids::share_id(&team, &nonce);
            let body = OpBody::Team(TeamOp::ShareCreate {
                share,
                nonce,
                name: name.into(),
                creds: CredsMode::None,
                relay: hub_id.public(),
                creator: Dev {
                    member: ids::member_id(&team, &opub.ed25519_pub),
                    device: opub.clone(),
                    name: "owner".into(),
                },
                basis: gref.clone(),
            });
            roster::append(&os, &owner, body.clone()).unwrap();
            // the share log's genesis is the same op, signed by the creator in the share domain
            let space = domain::open_share(&owner_paths, &team, &share, &os).unwrap();
            roster::append(&space, &owner, body).unwrap();
            shares.push(share);
        }
        let (share_a, share_b) = (shares[0], shares[1]);
        let sa = domain::open_share(&owner_paths, &team, &share_a, &os).unwrap();
        let wpub = writer.public();
        roster::append(
            &sa,
            &owner,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share: share_a,
                members: vec![ShareMember {
                    member: ids::member_id(&team, &wpub.ed25519_pub),
                    device: wpub,
                    name: "writer".into(),
                    role: Role::Writer,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: [0; 32],
                rotate: None,
                pending_rewrap: vec![],
                history_links: vec![],
                grants: vec![],
                basis: first_op_ref(&sa, &did(&owner)),
            }),
        )
        .unwrap();
        // What the join hands the writer: the roster and the genesis of its space (a member has to
        // know the Hub's relay key before any round).
        {
            let wr = domain::open(&writer_paths, &team, &team, DomainKind::Roster).unwrap();
            bootstrap::ingest_ordered(&wr, bootstrap::roster_ops(&os).unwrap()).unwrap();
            let ws = domain::open_share(&writer_paths, &team, &share_a, &wr).unwrap();
            let genesis_op = bootstrap::roster_ops(&sa).unwrap().remove(0);
            bootstrap::ingest_ordered(&ws, vec![genesis_op]).unwrap();
        }
        drop((sa, os));
        // The genesis reaches the Hub through the claim door, not through a round.
        let hr = domain::open(&hub, &team, &team, DomainKind::Roster).unwrap();
        if let IngestOutcome::Rejected(why) = hr.sync_ingest(genesis).unwrap() {
            panic!("genesis refused: {why}");
        }
        drop(hr);
        Self {
            _dir: dir,
            hub,
            pw,
            hub_id,
            owner,
            owner_paths,
            writer,
            writer_paths,
            team,
            gref,
            share_a,
            share_b,
        }
    }

    fn store(&self, p: &ProfilePaths, dom: DomainId) -> LauncherStore {
        let roster = domain::open(p, &self.team, &self.team, DomainKind::Roster).unwrap();
        if dom == self.team {
            roster
        } else {
            domain::open_share(p, &self.team, &dom, &roster).unwrap()
        }
    }

    fn hub_store(&self, dom: DomainId) -> LauncherStore {
        let kind = if dom == self.team {
            DomainKind::Roster
        } else {
            DomainKind::Share
        };
        domain::open(&self.hub, &self.team, &dom, kind).unwrap()
    }

    /// One round of `who` on `dom`; both ends must succeed.
    fn round(&self, who: &DeviceIdentity, paths: &ProfilePaths, dom: DomainId) -> RoundSummary {
        let kind = if dom == self.team {
            DomainKind::Roster
        } else {
            DomainKind::Share
        };
        let store = self.store(paths, dom);
        let (client, served) = round_with(&self.hub, &self.hub_id, who, &store, dom, kind);
        assert!(served.unwrap(), "the Hub refused a round it should serve");
        client.unwrap()
    }

    fn sync_all(&self) {
        for (id, p) in [
            (&self.owner, &self.owner_paths),
            (&self.writer, &self.writer_paths),
        ] {
            self.round(id, p, self.team);
            self.round(id, p, self.share_a);
        }
    }
}

fn read_rendered(paths: &ProfilePaths) -> String {
    std::fs::read_to_string(authkeys::hub_dir(paths).join("authorized_keys.rendered")).unwrap()
}

fn lines_of(text: &str, kind: usize) -> Vec<&str> {
    text.lines()
        .filter(|l| authkeys::line_template(l) == Some(kind))
        .collect()
}

// ---- authkeys --------------------------------------------------------------------------------

#[test]
fn authkeys_regex_property() {
    use rand_chacha::rand_core::{RngCore, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(81);
    let mut key = || {
        let mut k = [0u8; 32];
        rng.fill_bytes(&mut k);
        k
    };
    let good: Vec<(String, [u8; 32])> = (0..40).map(|i| (hex16(i), key())).collect();
    // Hostile ids: each could break out of the quoted command; none may be rendered.
    let hostile = [
        "ZZZZZZZZZZZZZZZZ",
        "0123456789ABCDEF",
        "0123456789abcde",
        "0123456789abcdef0",
        "0123456789abcde\"",
        "0123456789abcde\n",
        "",
    ];
    let mut devices = good.clone();
    devices.extend(hostile.iter().map(|h| (h.to_string(), key())));
    let invites: Vec<(InviteId, [u8; 32])> =
        (0..10).map(|i| (DomainId([i + 100; 8]), key())).collect();
    let goodbyes: Vec<(String, [u8; 32])> = (50..60).map(|i| (hex16(i), key())).collect();
    for claim in [
        None,
        Some(authkeys::ClaimDoor::Normal(key())),
        Some(authkeys::ClaimDoor::Restore(key())),
    ] {
        let lines = authkeys::render_lines(&devices, &invites, &goodbyes, claim);
        let expected = good.len() + invites.len() + goodbyes.len() + usize::from(claim.is_some());
        assert_eq!(
            lines.len(),
            expected,
            "hostile ids are skipped, nothing else"
        );
        for l in &lines {
            assert!(
                authkeys::line_template(l).is_some(),
                "line matches no template: {l}"
            );
            assert_eq!(l.matches('\n').count(), 0);
        }
        // exactly one template per line, checked against lines built by format!
        for (d, k) in &good {
            let want = format!(
                "restrict,command=\"sshub team-serve --device {d}\" ssh-ed25519 {}",
                authkeys::ssh_wire_blob_b64(k)
            );
            assert_eq!(lines.iter().filter(|l| **l == want).count(), 1);
        }
        assert_eq!(
            lines
                .iter()
                .filter(|l| authkeys::line_template(l) == Some(1))
                .count(),
            10
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| authkeys::line_template(l) == Some(2))
                .count(),
            10
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| authkeys::line_template(l) == Some(3))
                .count(),
            usize::from(claim.is_some())
        );
    }
    // The blob is the SSH wire format: 68 base64 characters, 51 bytes, "ssh-ed25519" then the key.
    let k = key();
    let blob = authkeys::ssh_wire_blob_b64(&k);
    assert_eq!(blob.len(), 68);
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
    let raw = STANDARD_NO_PAD.decode(&blob).unwrap();
    assert_eq!(&raw[..4], &[0, 0, 0, 11]);
    assert_eq!(&raw[4..15], b"ssh-ed25519");
    assert_eq!(&raw[15..19], &[0, 0, 0, 32]);
    assert_eq!(&raw[19..], &k[..]);
    // Near misses do not match any template.
    let line = authkeys::authkey_line(authkeys::Template::Member(&hex16(1)), &k);
    for bad in [
        format!("{line} "),
        format!(" {line}"),
        line.replace("restrict,", "restrict,port-forwarding,"),
        line.replace("--device", "--devices"),
        line.replace(&hex16(1), &"A".repeat(16)),
        line.replace("ssh-ed25519", "ssh-rsa"),
        line.replace("team-serve --device", "team-serve --device 00 --invite"),
    ] {
        assert_eq!(authkeys::line_template(&bad), None, "{bad}");
    }
}

#[test]
fn render_generation_never_decreases() {
    let fx = Fx::new();
    fx.sync_all();
    let g1 = authkeys::render(&fx.hub).unwrap();
    assert_eq!(
        g1 as i64,
        op_count(&fx.hub_store(fx.team)),
        "the generation is the roster op count"
    );
    assert!(g1 > 0);
    let text1 = read_rendered(&fx.hub);
    // A render by a process that saw a newer roster left a higher generation: this one must not win.
    let gen = authkeys::hub_dir(&fx.hub).join("authorized_keys.rendered.gen");
    std::fs::write(&gen, (g1 + 5).to_string()).unwrap();
    assert_eq!(authkeys::render(&fx.hub).unwrap(), g1 + 5);
    assert_eq!(read_rendered(&fx.hub), text1);
    assert_eq!(std::fs::read_to_string(&gen).unwrap(), (g1 + 5).to_string());
    // The restore door resets the generation, then an older database renders.
    authkeys::reset_generation(&fx.hub).unwrap();
    assert!(!gen.exists());
    assert_eq!(authkeys::render(&fx.hub).unwrap(), g1);
    assert_eq!(std::fs::read_to_string(&gen).unwrap(), g1.to_string());
}

#[test]
fn render_after_restart_heals_crash() {
    let fx = Fx::new();
    fx.sync_all();
    let os = fx.store(&fx.owner_paths, fx.team);
    invite_op(
        &os,
        &fx.owner,
        &fx.gref,
        DomainId([0x66; 8]),
        [0x44; 32],
        "open",
    );
    fx.round(&fx.owner, &fx.owner_paths, fx.team);
    let g1 = authkeys::render(&fx.hub).unwrap();
    let before = read_rendered(&fx.hub);
    let writer = did(&fx.writer);
    // owner, writer and the Hub's relay device; one open invite; no goodbye yet
    assert_eq!(lines_of(&before, 0).len(), 3);
    assert_eq!(lines_of(&before, 1).len(), 1);
    assert!(lines_of(&before, 2).is_empty());
    assert!(before.contains(&format!("--device {writer}\"")));

    // The removal commits on the Hub, then the process dies before it renders.
    let cut = roster::build_cut(&os, &fx.owner, &writer, false).unwrap();
    let removal = roster::append(
        &os,
        &fx.owner,
        OpBody::Team(TeamOp::MemberRemove {
            member: ids::member_id(&fx.team, &fx.writer.public().ed25519_pub),
            cuts: vec![cut],
            basis: fx.gref.clone(),
        }),
    )
    .unwrap();
    let hr = fx.hub_store(fx.team);
    assert!(!matches!(
        hr.sync_ingest(removal).unwrap(),
        IngestOutcome::Rejected(_)
    ));
    drop(hr);
    assert_eq!(
        read_rendered(&fx.hub),
        before,
        "the crash left the stale file"
    );

    // The next process start renders and heals it.
    let g2 = authkeys::render(&fx.hub).unwrap();
    assert!(g2 > g1);
    let after = read_rendered(&fx.hub);
    assert!(
        !lines_of(&after, 0).iter().any(|l| l.contains(&writer)),
        "the cut member's line is gone"
    );
    assert_eq!(lines_of(&after, 0).len(), 2);
    assert_eq!(lines_of(&after, 2).len(), 1);
    assert!(lines_of(&after, 2)[0].contains(&format!("team-goodbye --device {writer}\"")));
    let stub = std::fs::read_to_string(
        authkeys::hub_dir(&fx.hub)
            .join("goodbye")
            .join(format!("{writer}.txt")),
    )
    .unwrap();
    assert!(stub.starts_with("sshub-goodbye v1 "));
    assert!(stub.contains(&format!("device={writer}")));
}

#[test]
fn render_uses_read_transaction_only() {
    let fx = Fx::new();
    fx.sync_all();
    authkeys::render(&fx.hub).unwrap();
    // After this no connection to the roster remains: any write by the next render would
    // checkpoint into the main file or leave WAL frames, and the bytes would change.
    let db = fx
        .hub
        .root
        .join("teams")
        .join(fx.team.hex())
        .join("roster.db");
    let snapshot = || {
        let wal = PathBuf::from(format!("{}-wal", db.display()));
        (std::fs::read(&db).unwrap(), std::fs::read(&wal).ok())
    };
    let before = snapshot();
    for _ in 0..3 {
        authkeys::render(&fx.hub).unwrap();
    }
    assert!(snapshot() == before, "render wrote to the roster database");
    // and inside the snapshot a writer cannot be started by an accessor: the read transaction is
    // closed again afterwards (a second render works, and a writer can take the lock at once)
    let store = fx.hub_store(fx.team);
    store
        .with_conn(|c| {
            c.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn claim_line_only_while_claim_hash_exists() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_at(dir.path());
    let hd = authkeys::hub_dir(&paths);
    std::fs::create_dir_all(&hd).unwrap();
    assert_eq!(authkeys::render(&paths).unwrap(), 0);
    assert_eq!(
        read_rendered(&paths),
        "",
        "an empty Hub has no door until init"
    );
    std::fs::write(hd.join("claim.hash"), "ab".repeat(32)).unwrap();
    std::fs::write(hd.join("claim.pub"), hex::encode([9u8; 32])).unwrap();
    authkeys::render(&paths).unwrap();
    let text = read_rendered(&paths);
    assert_eq!(text.lines().count(), 1);
    assert_eq!(
        text.trim_end(),
        authkeys::authkey_line(authkeys::Template::Claim { restore: false }, &[9; 32])
    );
    std::fs::write(hd.join("claim.restore"), "").unwrap();
    authkeys::render(&paths).unwrap();
    assert_eq!(
        read_rendered(&paths).trim_end(),
        authkeys::authkey_line(authkeys::Template::Claim { restore: true }, &[9; 32])
    );
    authkeys::close_claim_door(&paths).unwrap();
    assert!(!hd.join("claim.hash").exists() && !hd.join("claim.restore").exists());
    assert_eq!(
        read_rendered(&paths),
        "",
        "the claim line leaves with the door"
    );
}

fn run_self(test: &str, envs: &[(&str, String)]) -> std::process::Output {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("team::tests::hub::{test}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn claim_serve_after_setup_answers_already_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_self(
        "child_claim_serve",
        &[("SSHUB_TH1_CLAIM_ROOT", dir.path().display().to_string())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("Can't claim: this Hub is already set up."),
        "{err}"
    );
}

/// Child of `claim_serve_after_setup_answers_already_set_up`: no `claim.hash` on this volume.
#[test]
fn child_claim_serve() {
    let Ok(root) = std::env::var("SSHUB_TH1_CLAIM_ROOT") else {
        return;
    };
    let paths = paths_at(Path::new(&root));
    assert_eq!(hub::main_claim_serve(&paths, &[]).unwrap(), 1);
}

#[test]
fn hub_forced_command_sees_same_profile_root() {
    let dir = tempfile::tempdir().unwrap();
    // Verbatim: not normalised, not canonicalised, not suffixed with a profile name.
    let data = format!("{}/volume/./sshub", dir.path().display());
    let out = run_self(
        "child_profile_root",
        &[
            ("SSHUB_TH1_PROFILE_ROOT", "1".into()),
            ("SSHUB_DATA_DIR", data.clone()),
            ("SSHUB_CONFIG_DIR", format!("{}/cfg", dir.path().display())),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(&format!("ROOT={data}\n")), "{text}");
    assert!(text.contains("COMPAT=true"), "{text}");
}

/// Child of `hub_forced_command_sees_same_profile_root`: resolves the profile the way the
/// headless commands (and so the forced command) do.
#[test]
fn child_profile_root() {
    if std::env::var("SSHUB_TH1_PROFILE_ROOT").is_err() {
        return;
    }
    let crate::profile::Startup::Silent(p) =
        crate::profile::resolve_startup(&crate::profile::StartupOptions::default(), false).unwrap()
    else {
        panic!("a data dir override must resolve without the picker");
    };
    println!("ROOT={}", p.root.display());
    println!("COMPAT={}", p.compat);
}

// ---- goodbye ---------------------------------------------------------------------------------

fn cut_row(device: &str, team: &str, by: &str) -> CutRow {
    CutRow {
        device: device.into(),
        by: hex16(0xaa),
        by_name: by.into(),
        at: 1_700_000_000,
        team_name: team.into(),
        chain_link: vec![1, 2, 3, 250],
        ed25519: [7; 32],
    }
}

fn stub_line_ok(i: usize, l: &str) -> bool {
    match i {
        0 => {
            l.starts_with("sshub-goodbye v1 device=")
                && l.matches(" by=").count() == 1
                && l.matches(" at=").count() == 1
                && l.matches('"').count() == 4
                && !l.chars().any(|c| c.is_control())
        }
        1 => l
            .strip_prefix("link=")
            .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit())),
        _ => false,
    }
}

#[test]
fn goodbye_stub_templates_only() {
    let hostile = "Mal\nsshub team-serve --device 0000000000000000\u{202E}\"\"\x1b[2J\u{2066}";
    let cut = cut_row(&hex16(1), hostile, hostile);
    let text = goodbye::stub_text(&cut);
    assert!(text.ends_with('\n'));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "exactly the two line templates: {text:?}");
    for (i, l) in lines.iter().enumerate() {
        assert!(stub_line_ok(i, l), "line {i} off template: {l:?}");
    }
    assert_eq!(lines[1], "link=010203fa");
    for bad in ['\n', '\u{202E}', '\u{2066}', '"', '\x1b'] {
        assert!(!clean_name(hostile).contains(bad));
    }
    assert_eq!(clean_name(&"x".repeat(500)).chars().count(), 64);

    // On disk: written for exactly that device, pruned when it leaves the window.
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_at(dir.path());
    let other = cut_row(&hex16(2), "Acme", "Ann");
    goodbye::render_set(&paths, &[cut.clone(), other.clone()]).unwrap();
    let gdir = authkeys::hub_dir(&paths).join("goodbye");
    assert_eq!(
        std::fs::read_to_string(gdir.join(format!("{}.txt", hex16(1)))).unwrap(),
        text
    );
    assert_eq!(
        std::fs::read_to_string(gdir.join(format!("{}.txt", hex16(2)))).unwrap(),
        goodbye::stub_text(&other)
    );
    goodbye::render_set(&paths, &[other]).unwrap();
    assert!(!gdir.join(format!("{}.txt", hex16(1))).exists());
    assert!(gdir.join(format!("{}.txt", hex16(2))).exists());
    // A device id that is not 16 hex never becomes a path.
    assert!(goodbye::write_stub(&paths, &cut_row("../../etc/passwd", "t", "a")).is_err());
    assert!(goodbye::stub_path(&paths, "..").is_err());
    // main_goodbye prints the file and nothing for an unknown device (exit 1).
    assert_eq!(
        hub::main_goodbye(&paths, &["--device".into(), hex16(9)]).unwrap(),
        1
    );
    assert_eq!(
        hub::main_goodbye(&paths, &["--device".into(), "nothex".into()]).unwrap(),
        2
    );
}

// ---- grammar and routing ---------------------------------------------------------------------

#[test]
fn grammar_rejects_non_hex_and_extra_tokens() {
    let id = hex16(0xab);
    let dom = DomainId::parse(&id).unwrap();
    assert_eq!(
        parse_original_command(&format!("sync {id}"), Allow::Device).unwrap(),
        Cmd::Sync(dom)
    );
    assert_eq!(
        parse_original_command(&format!("join {id}"), Allow::Device).unwrap(),
        Cmd::Join(dom)
    );
    for bad in [
        "".to_string(),
        "sync".into(),
        "sync ".into(),
        format!("sync {id} "),
        format!("sync  {id}"),
        format!(" sync {id}"),
        format!("sync {id}\n"),
        format!("sync {id} extra"),
        format!("sync {id}; id"),
        format!("sync {}", id.to_uppercase()),
        format!("sync {}", &id[..15]),
        format!("sync {id}0"),
        "sync 0123456789abcdeg".into(),
        format!("SYNC {id}"),
        format!("sync-serve {id}"),
        format!("sync\t{id}"),
        format!("sync {id}{id}"),
        "sync ../../etc/passwd".into(),
        format!("cat {id}"),
        format!("syncjoin {id}"),
    ] {
        assert!(
            parse_original_command(&bad, Allow::Device).is_err(),
            "accepted {bad:?}"
        );
    }
    // An invite key opens only its own `join`.
    let inv = DomainId::parse(&hex16(0x12)).unwrap();
    assert!(parse_original_command(&format!("join {}", hex16(0x12)), Allow::Invite(inv)).is_ok());
    assert!(parse_original_command(&format!("join {id}"), Allow::Invite(inv)).is_err());
    assert!(parse_original_command(&format!("sync {}", hex16(0x12)), Allow::Invite(inv)).is_err());
}

#[test]
fn team_serve_flag_routes_to_one_parser() {
    let (d, i) = (hex16(0xab), hex16(2));
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        parse_serve_args(&args(&["--device", &d])).unwrap(),
        Mode::Device(d.clone())
    );
    assert_eq!(
        parse_serve_args(&args(&["--invite", &i])).unwrap(),
        Mode::Invite(DomainId::parse(&i).unwrap())
    );
    for bad in [
        args(&[]),
        args(&["--device"]),
        args(&["--device", &d, "--invite", &i]),
        args(&["--device", &d, "x"]),
        args(&["--device", "XYZ"]),
        args(&["--device", &d.to_uppercase()]),
        args(&["--user", &d]),
        args(&[&d]),
    ] {
        assert!(parse_serve_args(&bad).is_err(), "accepted {bad:?}");
    }
    // Both flags end in the same grammar: a member key opens sync and the admin side of join, an
    // invite key only the joiner side of its own invite.
    let dev = Mode::Device(d.clone());
    let inv = Mode::Invite(DomainId::parse(&i).unwrap());
    assert_eq!(
        route(&dev, &format!("sync {i}")).unwrap(),
        Route::Sync(DomainId::parse(&i).unwrap())
    );
    assert_eq!(
        route(&dev, &format!("join {i}")).unwrap(),
        Route::Admin(DomainId::parse(&i).unwrap())
    );
    assert_eq!(
        route(&inv, &format!("join {i}")).unwrap(),
        Route::Joiner(DomainId::parse(&i).unwrap())
    );
    assert!(route(&inv, &format!("sync {i}")).is_err());
    assert!(route(&inv, &format!("join {d}")).is_err());
    assert!(route(&dev, "").is_err());

    // The roster door: a member key only, never an invite key.
    assert_eq!(
        route(&dev, &format!("roster {i}")).unwrap(),
        Route::Roster(DomainId::parse(&i).unwrap())
    );
    assert!(route(&inv, &format!("roster {i}")).is_err());
}

#[test]
fn roster_door_serves_members_and_only_the_roster_chain() {
    use crate::sync::protocol::tests::pipe_pair;
    let fx = Fx::new();
    fx.sync_all();
    let fetch = |who: &str, dom: &DomainId| {
        let (mut a, mut b) = pipe_pair();
        let served = hub::serve_roster(&fx.hub, who, dom, &mut b).unwrap();
        (served, bootstrap::roster_door_fetch(&mut a))
    };

    // A member gets exactly the roster log: every op belongs to the roster domain.
    let (served, ops) = fetch(&did(&fx.writer), &fx.team);
    assert!(served);
    let ops = ops.unwrap();
    assert_eq!(ops.len() as i64, op_count(&fx.hub_store(fx.team)));
    assert!(
        ops.iter().all(|o| o.domain == Some(fx.team.0)),
        "a share op came through the roster door"
    );

    // A key that is not in the roster gets a Bye and no op.
    let (served, ops) = fetch(&hex16(0x55), &fx.team);
    assert!(!served);
    assert!(format!("{:#}", ops.unwrap_err()).contains("not a member"));

    // A member cannot read a space through it.
    let (served, ops) = fetch(&did(&fx.writer), &fx.share_a);
    assert!(!served);
    assert!(ops.is_err());
}

// ---- the round guard -------------------------------------------------------------------------

fn hello(device: &str, domain: Option<&str>, format: Option<u16>) -> Value {
    let mut v = json!({"t": "hello", "proto": 1, "min_proto": 1, "device_id": device});
    if let Some(d) = domain {
        v["domain"] = json!(d);
    }
    if let Some(f) = format {
        v["team_format"] = json!(f);
    }
    v
}

#[test]
fn serve_ends_round_if_device_differs_from_line() {
    let dom = DomainId::parse(&hex16(7)).unwrap();
    let line_device = hex16(1);
    let attempt = |h: Value| {
        let (mut client, mut server) = pipe_pair();
        client.send(&h).unwrap();
        let mut guard = LineGuard::new(&mut server, &line_device, dom);
        let r = guard.recv_first();
        let format = guard.team_format;
        drop(guard);
        let reply = client.recv().ok();
        (r, format, reply)
    };
    // the honest Hello passes and its format is remembered
    let (r, format, reply) = attempt(hello(&line_device, Some(&dom.hex()), Some(1)));
    assert!(r.is_ok());
    assert_eq!(format, Some(1));
    assert!(
        reply.is_none(),
        "nothing is sent to an honest client by the guard"
    );
    // another device's Hello on this device's line ends the round with a Bye
    for (h, why) in [
        (
            hello(&hex16(2), Some(&dom.hex()), Some(1)),
            "device differs from the key",
        ),
        (
            hello(&line_device, None, Some(1)),
            "domain missing or not allowed",
        ),
        (
            hello(&line_device, Some(&hex16(8)), Some(1)),
            "domain missing or not allowed",
        ),
        (json!({"t": "auth", "sig": "00"}), "expected hello"),
    ] {
        let (r, format, reply) = attempt(h);
        assert!(r.is_err());
        assert_eq!(format, None);
        let reply = reply.expect("a Bye frame");
        assert_eq!(reply["t"], "bye");
        assert_eq!(reply["reason"], why);
    }
}

// ---- admission -------------------------------------------------------------------------------

#[test]
fn hub_refuses_domain_not_in_members_log() {
    let fx = Fx::new();
    fx.sync_all();
    let (w, o) = (did(&fx.writer), did(&fx.owner));
    let ok = |kind| Admit::Ok {
        team: fx.team,
        kind,
    };
    // member of A: the roster and A yes, B no
    assert_eq!(
        admit(&fx.hub, &w, &fx.team).unwrap(),
        ok(DomainKind::Roster)
    );
    assert_eq!(
        admit(&fx.hub, &w, &fx.share_a).unwrap(),
        ok(DomainKind::Share)
    );
    assert_eq!(
        admit(&fx.hub, &w, &fx.share_b).unwrap(),
        Admit::Refused("not a member of this space")
    );
    // the owner created both
    assert_eq!(
        admit(&fx.hub, &o, &fx.share_b).unwrap(),
        ok(DomainKind::Share)
    );
    // a stranger gets nothing, and a space that does not exist creates no file
    let stranger = hex16(0x55);
    assert_eq!(
        admit(&fx.hub, &stranger, &fx.team).unwrap(),
        Admit::Refused("not a member of this team")
    );
    let unknown = DomainId([0x99; 8]);
    assert_eq!(
        admit(&fx.hub, &w, &unknown).unwrap(),
        Admit::Refused("no such space")
    );
    let teamdir = domain::team_dir(&fx.hub, &fx.team);
    assert!(!teamdir.join(format!("share-{}.db", unknown.hex())).exists());
    // through a real served round: the Hub says Bye and the client gets nothing
    let (mut a, mut b) = pipe_pair();
    let hub_id = &fx.hub_id;
    let served = std::thread::scope(|s| {
        let h = s.spawn(|| serve_domain(&fx.hub, hub_id, &w, &fx.share_b, &mut b));
        let got = a.recv().unwrap();
        assert_eq!(got["t"], "bye");
        h.join().unwrap().unwrap()
    });
    assert!(!served);
    // the one-line removal: after a cut the same device is refused at the roster too
    let os = fx.store(&fx.owner_paths, fx.team);
    let cut = roster::build_cut(&os, &fx.owner, &w, false).unwrap();
    let removal = roster::append(
        &os,
        &fx.owner,
        OpBody::Team(TeamOp::MemberRemove {
            member: ids::member_id(&fx.team, &fx.writer.public().ed25519_pub),
            cuts: vec![cut],
            basis: fx.gref.clone(),
        }),
    )
    .unwrap();
    fx.hub_store(fx.team).sync_ingest(removal).unwrap();
    assert_eq!(
        admit(&fx.hub, &w, &fx.team).unwrap(),
        Admit::Refused("not a member of this team")
    );
}

// ---- quota -----------------------------------------------------------------------------------

#[test]
fn quota_caps_reject_and_log() {
    assert_eq!(quota::DOMAIN_DB_BYTES_CAP, 256 * 1024 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let team = DomainId([3; 8]);
    let share = DomainId([4; 8]);
    let tdir = dir.path().join("teams").join(team.hex());
    std::fs::create_dir_all(&tdir).unwrap();
    let roster_db = tdir.join("roster.db");
    let share_db = tdir.join(format!("share-{}.db", share.hex()));
    // a missing file is empty; exactly at the cap is allowed
    assert_eq!(quota::check_domain_db(&share_db), Ok(()));
    let f = std::fs::File::create(&share_db).unwrap();
    f.set_len(quota::DOMAIN_DB_BYTES_CAP).unwrap();
    assert_eq!(quota::check_domain_db(&share_db), Ok(()));
    f.set_len(quota::DOMAIN_DB_BYTES_CAP + 1).unwrap();
    assert_eq!(
        quota::check_domain_db(&share_db),
        Err("domain full".to_string())
    );
    // the WAL counts too
    let r = std::fs::File::create(&roster_db).unwrap();
    r.set_len(quota::DOMAIN_DB_BYTES_CAP - 10).unwrap();
    assert_eq!(quota::check_domain_db(&roster_db), Ok(()));
    let wal = std::fs::File::create(tdir.join("roster.db-wal")).unwrap();
    wal.set_len(11).unwrap();
    assert_eq!(
        quota::check_domain_db(&roster_db),
        Err("domain full".to_string())
    );
    // the log line names the domain, the device and the reason, and cannot be forged by a name
    let mut sink = Vec::new();
    quota::write_reject(&mut sink, &share, &hex16(1), "domain full");
    let line = String::from_utf8(sink).unwrap();
    assert_eq!(
        line,
        format!(
            "sshub team-hub: rejected domain={} device={} why=domain full\n",
            share.hex(),
            hex16(1)
        )
    );
    let forged = quota::reject_line(
        &share,
        "x\nsshub team-hub: rejected domain=0000000000000000",
        "why",
    );
    assert_eq!(forged.lines().count(), 1);
    // domain_of: the file names the domain a reject is logged for
    assert_eq!(
        quota::reject_line(&team, "-", "domain full")
            .matches(&team.hex())
            .count(),
        1
    );
}

// ---- hub key ---------------------------------------------------------------------------------

#[test]
fn hubkey_chain_replay_older_rejected() {
    let key = |generation: u64, prev: Option<[u8; 32]>| HubRef {
        address: format!("hub{generation}.test:2222"),
        ssh_fp: [generation as u8; 32],
        generation,
        prev,
    };
    // a pin at generation 3 takes only a higher one
    assert!(hub::hubkey_acceptable(3, &key(4, Some([3; 32]))).is_ok());
    assert!(hub::hubkey_acceptable(3, &key(9, None)).is_ok());
    for old in [0, 1, 2, 3] {
        let err = hub::hubkey_acceptable(3, &key(old, Some([old as u8; 32]))).unwrap_err();
        assert!(
            err.to_string().contains("does not replace generation 3"),
            "{err}"
        );
    }
    // walking a chain a Hub replays out of order: only the strictly rising ones are taken
    let mut pin = 1;
    let mut taken = Vec::new();
    for g in [2, 3, 2, 4, 1, 4, 5] {
        if hub::hubkey_acceptable(pin, &key(g, None)).is_ok() {
            pin = g;
            taken.push(g);
        }
    }
    assert_eq!(taken, vec![2, 3, 4, 5]);
}

// ---- backup and restore ----------------------------------------------------------------------

#[test]
fn backup_roundtrip_online() {
    let fx = Fx::new();
    fx.sync_all();
    std::fs::create_dir_all(authkeys::hub_dir(&fx.hub).join("ssh-host-keys")).unwrap();
    std::fs::write(
        authkeys::hub_dir(&fx.hub).join("ssh-host-keys/ssh_host_ed25519_key"),
        b"host key bytes",
    )
    .unwrap();
    let out = fx._dir.path().join("hub.bak");

    // The Hub keeps writing while the backup runs (it is online).
    let stop = std::sync::atomic::AtomicBool::new(false);
    let writes = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let store = fx.hub_store(fx.team);
            let mut n = 0u32;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                store
                    .with_conn(|c| {
                        c.execute(
                            "INSERT OR REPLACE INTO team_device_format (device_id, team_format, at) VALUES (?1, 1, ?2)",
                            rusqlite::params![hex16((n % 200) as u8), n],
                        )?;
                        Ok(())
                    })
                    .expect("a writer is never locked out by the backup");
                n += 1;
            }
            n
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        hub::backup_with(&fx.hub, &fx.pw, &out, None).unwrap();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        h.join().unwrap()
    });
    assert!(writes > 0);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // restore onto an empty volume
    let hub2 = paths_at(&fx._dir.path().join("hub2"));
    let pw2 = MemoryPasswordStore::default();
    hub::restore_with(&hub2, &pw2, &out, None).unwrap();
    for dom in [fx.team, fx.share_a, fx.share_b] {
        let kind = if dom == fx.team {
            DomainKind::Roster
        } else {
            DomainKind::Share
        };
        let restored = domain::open(&hub2, &fx.team, &dom, kind).unwrap();
        assert_eq!(
            op_hashes(&restored),
            op_hashes(&fx.hub_store(dom)),
            "domain {}",
            dom.hex()
        );
    }
    assert!(op_count(&fx.hub_store(fx.team)) > 1);
    let key = |p: &ProfilePaths, f: &str| std::fs::read(authkeys::hub_dir(p).join(f)).unwrap();
    assert_eq!(key(&hub2, "device.key"), key(&fx.hub, "device.key"));
    assert_eq!(
        key(&hub2, "ssh-host-keys/ssh_host_ed25519_key"),
        b"host key bytes"
    );
    assert_eq!(
        pw2.get("team-hub-key").unwrap(),
        fx.pw.get("team-hub-key").unwrap()
    );
    assert!(pw2.get("team-hub-key").unwrap().is_some());
    // the restored Hub is the same device and rendered its keys from the restored roster
    assert_eq!(
        did(&domain::hub_identity(&hub2, &pw2).unwrap()),
        did(&fx.hub_id)
    );
    assert_eq!(lines_of(&read_rendered(&hub2), 0).len(), 3);
    assert_eq!(
        std::fs::metadata(authkeys::hub_dir(&hub2).join("device.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // encrypted: the passphrase is needed and a wrong one fails
    let enc = fx._dir.path().join("hub.enc");
    hub::backup_with(&fx.hub, &fx.pw, &enc, Some("correct horse")).unwrap();
    let raw = std::fs::read(&enc).unwrap();
    assert!(!raw.windows(14).any(|w| w == b"host key bytes"));
    let hub3 = paths_at(&fx._dir.path().join("hub3"));
    let pw3 = MemoryPasswordStore::default();
    assert!(hub::restore_with(&hub3, &pw3, &enc, None).is_err());
    assert!(hub::restore_with(&hub3, &pw3, &enc, Some("wrong")).is_err());
    hub::restore_with(&hub3, &pw3, &enc, Some("correct horse")).unwrap();
    assert_eq!(key(&hub3, "device.key"), key(&fx.hub, "device.key"));
    // a backup with an entry outside the allow-list is refused before anything is written
    let evil = fx._dir.path().join("evil.bak");
    let mut bytes = b"SSHTHB1\0".to_vec();
    let name = b"teams/../../etc/x";
    bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
    bytes.extend_from_slice(name);
    bytes.extend_from_slice(&0u64.to_be_bytes());
    bytes.extend_from_slice(&0u16.to_be_bytes());
    std::fs::write(&evil, bytes).unwrap();
    assert!(hub::restore_with(&paths_at(&fx._dir.path().join("hub4")), &pw3, &evil, None).is_err());
}

#[test]
fn restore_then_member_round_succeeds_without_member_action() {
    let fx = Fx::new();
    fx.sync_all();
    let out = fx._dir.path().join("hub.bak");
    hub::backup_with(&fx.hub, &fx.pw, &out, None).unwrap();
    // The Hub is lost; a new volume gets the backup. Members do nothing at all.
    let hub2 = paths_at(&fx._dir.path().join("hub2"));
    let pw2 = MemoryPasswordStore::default();
    hub::restore_with(&hub2, &pw2, &out, None).unwrap();
    let hub2_id = domain::hub_identity(&hub2, &pw2).unwrap();
    for (id, p) in [(&fx.owner, &fx.owner_paths), (&fx.writer, &fx.writer_paths)] {
        for dom in [fx.team, fx.share_a] {
            let kind = if dom == fx.team {
                DomainKind::Roster
            } else {
                DomainKind::Share
            };
            let store = fx.store(p, dom);
            let (client, served) = round_with(&hub2, &hub2_id, id, &store, dom, kind);
            assert!(served.unwrap());
            client.expect("the member's round after a Hub restore needs no member action");
            // pair isolation: no ratchet state is written in a team database
            assert_eq!(pair_rows(&store), 0);
            assert_eq!(
                pair_rows(&domain::open(&hub2, &fx.team, &dom, kind).unwrap()),
                0
            );
        }
    }
}

#[test]
fn hub_restored_from_older_backup_members_repush_tails_roster_converges() {
    let fx = Fx::new();
    fx.sync_all();
    let old = fx._dir.path().join("old.bak");
    hub::backup_with(&fx.hub, &fx.pw, &old, None).unwrap();
    let hub_before = op_count(&fx.hub_store(fx.team));

    // Work that happens after the backup: a roster op and a host in space A, on the Hub.
    let os = fx.store(&fx.owner_paths, fx.team);
    invite_op(
        &os,
        &fx.owner,
        &fx.gref,
        DomainId([0x77; 8]),
        [0x33; 32],
        "later",
    );
    let sa = fx.store(&fx.owner_paths, fx.share_a);
    let owner_did = did(&fx.owner);
    sa.sync_append_local_with(&fx.owner, |seq| {
        Ok(OpBody::HostUpsert {
            host_uid: ids::creator_uid(&owner_did, seq).unwrap(),
            fields: HostFields {
                name: Some("db1".into()),
                address: Some("db1.test".into()),
                ..Default::default()
            },
        })
    })
    .unwrap();
    drop((os, sa));
    fx.round(&fx.owner, &fx.owner_paths, fx.team);
    fx.round(&fx.owner, &fx.owner_paths, fx.share_a);
    assert!(op_count(&fx.hub_store(fx.team)) > hub_before);

    // The Hub goes back in time (older backup restored over it).
    hub::restore_with(&fx.hub, &fx.pw, &old, None).unwrap();
    assert_eq!(op_count(&fx.hub_store(fx.team)), hub_before);
    // The generation was reset, so the restored (older) roster rendered.
    assert_eq!(authkeys::render(&fx.hub).unwrap() as i64, hub_before);

    // Members just sync: the owner re-pushes the tails, the roster converges.
    for dom in [fx.team, fx.share_a] {
        fx.round(&fx.owner, &fx.owner_paths, dom);
        fx.round(&fx.writer, &fx.writer_paths, dom);
        assert_eq!(
            op_hashes(&fx.hub_store(dom)),
            op_hashes(&fx.store(&fx.owner_paths, dom)),
            "domain {} did not converge",
            dom.hex()
        );
    }
    assert_eq!(
        op_hashes(&fx.store(&fx.writer_paths, fx.share_a)),
        op_hashes(&fx.hub_store(fx.share_a))
    );
    assert_eq!(
        authkeys::render(&fx.hub).unwrap() as i64,
        op_count(&fx.hub_store(fx.team))
    );
    assert_eq!(pair_rows(&fx.hub_store(fx.team)), 0);
}

// ---- two Hub processes -----------------------------------------------------------------------

const INGEST_OPS: usize = 25;

#[test]
fn two_hub_processes_ingest_same_domain_no_lock_error() {
    let fx = Fx::new();
    fx.sync_all();
    // Each member signs a run of hosts in space A; the two processes will ingest one run each.
    let mut files = Vec::new();
    for (id, p) in [(&fx.owner, &fx.owner_paths), (&fx.writer, &fx.writer_paths)] {
        let store = fx.store(p, fx.share_a);
        let me = did(id);
        for i in 0..INGEST_OPS {
            store
                .sync_append_local_with(id, |seq| {
                    Ok(OpBody::HostUpsert {
                        host_uid: ids::creator_uid(&me, seq).unwrap(),
                        fields: HostFields {
                            name: Some(format!("h{i}")),
                            address: Some("10.0.0.1".into()),
                            ..Default::default()
                        },
                    })
                })
                .unwrap();
        }
        let rows: Vec<Value> = store
            .with_conn(|c| {
                let mut st = c.prepare(
                    "SELECT canonical, signature FROM sync_ops WHERE device_id = ?1 AND kind = 'HostUpsert' ORDER BY seq",
                )?;
                let rows = st
                    .query_map([&me], |r| {
                        Ok(json!([hex::encode(r.get::<_, Vec<u8>>(0)?), hex::encode(r.get::<_, Vec<u8>>(1)?)]))
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(rows)
            })
            .unwrap();
        assert_eq!(rows.len(), INGEST_OPS);
        let file = fx._dir.path().join(format!("ops-{me}.json"));
        std::fs::write(&file, Value::Array(rows).to_string()).unwrap();
        files.push((me, file));
    }
    let go = fx._dir.path().join("go");
    let spawn = |ops: &Path| {
        let cfg = json!({
            "root": fx.hub.root, "team": fx.team.hex(), "domain": fx.share_a.hex(),
            "ops": ops, "go": go,
        });
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "team::tests::hub::child_hub_ingest",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SSHUB_TH1_INGEST", cfg.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let children = [spawn(&files[0].1), spawn(&files[1].1)];
    std::thread::sleep(std::time::Duration::from_millis(500));
    std::fs::write(&go, "go").unwrap();
    for c in children {
        let out = c.wait_with_output().unwrap();
        let (so, se) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(out.status.success(), "child failed:\n{so}\n{se}");
        assert!(
            !format!("{so}{se}").contains("database is locked"),
            "{so}{se}"
        );
        assert!(so.contains(&format!("ingested {INGEST_OPS}")), "{so}");
    }
    let hs = fx.hub_store(fx.share_a);
    for (me, _) in &files {
        let n: i64 = hs
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sync_ops WHERE device_id = ?1 AND kind = 'HostUpsert'",
                    [me],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(n as usize, INGEST_OPS, "every op of {me} was stored");
    }
}

/// One of the two processes of `two_hub_processes_ingest_same_domain_no_lock_error`: opens the
/// domain through `domain::open` like a `team-serve` would, waits for the start file, ingests.
#[test]
fn child_hub_ingest() {
    let Ok(cfg) = std::env::var("SSHUB_TH1_INGEST") else {
        return;
    };
    let cfg: Value = serde_json::from_str(&cfg).unwrap();
    let s = |k: &str| cfg[k].as_str().unwrap().to_string();
    let paths = ProfilePaths {
        data_root: s("root").into(),
        id: "p1".into(),
        name: "test".into(),
        root: s("root").into(),
        config_file: PathBuf::from(s("root")).join("config.toml"),
        ssh_config: PathBuf::from(s("root")).join("ssh_config"),
        compat: false,
    };
    let team = DomainId::parse(&s("team")).unwrap();
    let dom = DomainId::parse(&s("domain")).unwrap();
    let store = domain::open(&paths, &team, &dom, DomainKind::Share).unwrap();
    store
        .with_conn(|c| {
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let busy: i64 = c.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
            assert_eq!(mode, "wal");
            assert_eq!(busy, 30_000);
            Ok(())
        })
        .unwrap();
    let ops: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(s("ops")).unwrap()).unwrap();
    let go = PathBuf::from(s("go"));
    for _ in 0..3000 {
        if go.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(go.exists(), "no start signal");
    for pair in &ops {
        let canonical = hex::decode(pair[0].as_str().unwrap()).unwrap();
        let sig: [u8; 64] = hex::decode(pair[1].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let op = Op::from_canonical(&canonical, sig).unwrap();
        match store.sync_ingest(op) {
            Ok(IngestOutcome::Rejected(why)) => panic!("op refused: {why}"),
            Ok(_) => {}
            Err(e) => panic!("ingest failed: {e:#}"),
        }
    }
    println!("ingested {}", ops.len());
}

// ---- seen records ----------------------------------------------------------------------------

fn append_host(store: &LauncherStore, id: &DeviceIdentity, name: &str) {
    let me = did(id);
    store
        .sync_append_local_with(id, |seq| {
            Ok(OpBody::HostUpsert {
                host_uid: ids::creator_uid(&me, seq).unwrap(),
                fields: HostFields {
                    name: Some(name.into()),
                    address: Some("10.0.0.9".into()),
                    ..Default::default()
                },
            })
        })
        .unwrap();
}

fn seen_counter(offer: &[crate::sync::protocol::WireSeen], device: &str) -> Option<u64> {
    offer.iter().find(|r| r.device == device).map(|r| r.counter)
}

#[test]
fn seen_record_counter_rules() {
    let fx = Fx::new();
    fx.sync_all();
    let ws = fx.store(&fx.writer_paths, fx.share_a);
    let hs = fx.hub_store(fx.share_a);
    let (w, o) = (did(&fx.writer), did(&fx.owner));
    // in the past, so that the records dated t0 + 7 h are not "from the future" for the Hub's clock
    let t0 = crate::store::now_ts() - 8 * 3600;
    let hub_dev = did(&fx.hub_id);

    // client side: one own record, at most once per 6 h and only when the heads changed
    let r1 = seen::client_sink(&ws, &fx.writer, fx.share_a, t0).offer();
    assert_eq!(r1.len(), 1);
    assert_eq!(
        (r1[0].device.as_str(), r1[0].counter, r1[0].ts),
        (w.as_str(), 1, t0)
    );
    assert!(seen::verify_record(
        &fx.share_a,
        &fx.writer.public().ed25519_pub,
        &r1[0]
    ));
    assert!(
        !seen::verify_record(&fx.share_b, &fx.writer.public().ed25519_pub, &r1[0]),
        "bound to its domain"
    );
    assert!(
        seen::client_sink(&ws, &fx.writer, fx.share_a, t0 + 60)
            .offer()
            .is_empty(),
        "within 6 h"
    );
    assert!(
        seen::client_sink(&ws, &fx.writer, fx.share_a, t0 + 7 * 3600)
            .offer()
            .is_empty(),
        "heads unchanged"
    );
    append_host(&ws, &fx.writer, "changed");
    let r2 = seen::client_sink(&ws, &fx.writer, fx.share_a, t0 + 7 * 3600).offer();
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0].counter, 2);
    assert_ne!(r2[0].heads, r1[0].heads);

    // Hub side: newest counter per device, replays and resets dropped
    let hub = seen::hub_sink(&hs, fx.share_a);
    assert!(hub.offer().is_empty());
    hub.accept(&w, vec![r1[0].clone()]);
    assert_eq!(seen_counter(&hub.offer(), &w), Some(1));
    hub.accept(&w, vec![r1[0].clone()]);
    assert_eq!(hub.offer().len(), 1, "a replay stores nothing new");
    hub.accept(&w, vec![r2[0].clone()]);
    assert_eq!(seen_counter(&hub.offer(), &w), Some(2));
    hub.accept(&w, vec![r1[0].clone()]);
    assert_eq!(
        seen_counter(&hub.offer(), &w),
        Some(2),
        "a counter reset is dropped"
    );
    let mut forged = r2[0].clone();
    forged.counter = 9;
    hub.accept(&w, vec![forged]);
    assert_eq!(
        seen_counter(&hub.offer(), &w),
        Some(2),
        "a changed counter breaks the signature"
    );
    // only a device's own record is taken from it; a stranger is not a member
    let heads = r1[0].heads.clone();
    let owner_rec = seen::sign_record(&fx.owner, &fx.share_a, 1, t0, &heads);
    hub.accept(&w, vec![owner_rec.clone()]);
    assert_eq!(
        hub.offer().len(),
        1,
        "writer cannot submit the owner's record"
    );
    let stranger = DeviceIdentity::generate();
    hub.accept(
        &did(&stranger),
        vec![seen::sign_record(&stranger, &fx.share_a, 1, t0, &heads)],
    );
    assert_eq!(hub.offer().len(), 1, "member-only");
    hub.accept(&o, vec![owner_rec]);
    assert_eq!(hub.offer().len(), 2);

    // highest seen for this device: a client that lost its local record learns its counter from
    // the Hub's echo, so the next record is above it
    ws.with_conn(|c| Ok(c.execute("DELETE FROM team_seen", []).map(|_| ())?))
        .unwrap();
    seen::client_sink(&ws, &fx.writer, fx.share_a, t0 + 8 * 3600).accept(&hub_dev, hub.offer());
    append_host(&ws, &fx.writer, "changed again");
    let r3 = seen::client_sink(&ws, &fx.writer, fx.share_a, t0 + 14 * 3600).offer();
    assert_eq!(seen_counter(&r3, &w), Some(3));

    // a cut device counts only up to the counter its cut carries
    let cut = |counter| Cut {
        device: w.clone(),
        last_seq: 1,
        last_hash: [0; 32],
        target_basis: None,
        target_role_basis: fx.gref.clone(),
        last_seen_counter: counter,
        void_recovery: false,
    };
    let remove = |cuts| {
        OpBody::Team(TeamOp::MemberRemove {
            member: DomainId([1; 8]),
            cuts,
            basis: fx.gref.clone(),
        })
    };
    assert_eq!(seen::limit_in_body(&remove(vec![cut(7)]), &w), Some(7));
    assert_eq!(seen::limit_in_body(&remove(vec![cut(7)]), &o), None);
    assert_eq!(
        seen::limit_in_body(&OpBody::HostDelete { host_uid: [0; 16] }, &w),
        None
    );
}

#[test]
fn receipts_count_containment_through_void_ops() {
    let fx = Fx::new();
    let os = fx.store(&fx.owner_paths, fx.team);
    let (w2, w3, w4) = (
        add_member(&os, &fx.owner, &fx.gref, &fx.team, 0x12, "w2"),
        add_member(&os, &fx.owner, &fx.gref, &fx.team, 0x13, "w3"),
        add_member(&os, &fx.owner, &fx.gref, &fx.team, 0x14, "w4"),
    );
    let owner = did(&fx.owner);
    let before = {
        let h: i64 = os
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT MAX(seq) FROM sync_ops WHERE device_id = ?1",
                    [&owner],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        h as u64
    };
    let cut = roster::build_cut(&os, &fx.owner, &did(&fx.writer), false).unwrap();
    let removal = roster::append(
        &os,
        &fx.owner,
        OpBody::Team(TeamOp::MemberRemove {
            member: ids::member_id(&fx.team, &fx.writer.public().ed25519_pub),
            cuts: vec![cut],
            basis: fx.gref.clone(),
        }),
    )
    .unwrap();
    // a later owner op: containment of the removal through a head above it
    invite_op(
        &os,
        &fx.owner,
        &fx.gref,
        DomainId([0x16; 8]),
        [0x16; 32],
        "after",
    );
    drop(os);
    fx.round(&fx.owner, &fx.owner_paths, fx.team);

    let hr = fx.hub_store(fx.team);
    let head_at = |seq: u64| -> SeenHeadRef {
        let h: Vec<u8> = hr
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT op_hash FROM sync_ops WHERE device_id = ?1 AND seq = ?2",
                    rusqlite::params![owner, seq as i64],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        SeenHeadRef {
            device: owner.clone(),
            seq,
            prefix: hex::encode(&h[..8]),
        }
    };
    let later = head_at(removal.seq + 1);
    let sink = seen::hub_sink(&hr, fx.team);
    let now = crate::store::now_ts();
    let put = |id: &DeviceIdentity, heads: Vec<SeenHeadRef>, ts: i64| {
        sink.accept(
            &did(id),
            vec![seen::sign_record(id, &fx.team, 1, ts, &heads)],
        );
    };
    // w2 reports through a later op of the cutting admin
    put(&w2, vec![later.clone()], now);
    // w3 reported before the removal: its heads stop below the cut
    put(&w3, vec![head_at(before)], now - 1000);
    // w4 claims a head above the cut with a prefix that is not the op the roster holds, and a
    // record dated far in the future: refused outright (plan 3.15 item 12), so w4 has no record at all
    let mut wrong = later.clone();
    wrong.prefix = "0000000000000000".into();
    let far = seen::sign_record(&w4, &fx.team, 1, now + 864_000, &[wrong]);
    let res = seen::accept(&hr, fx.team, &did(&w4), vec![far]);
    assert!(
        res[0].is_err(),
        "a record dated ten days ahead is refused: {res:?}"
    );

    let r = seen::receipts_at(&hr, &removal.hash(), now).unwrap();
    assert_eq!(
        (r.reported, r.total),
        (1, 3),
        "the removed device and the cutting admin are not counted"
    );
    let missing: Vec<&str> = r.missing.iter().map(|m| m.0.as_str()).collect();
    assert_eq!(
        missing,
        vec![did(&w3).as_str(), did(&w4).as_str()],
        "oldest silence first"
    );
    assert_eq!(r.missing[0].1, "w3");
    assert!(
        r.missing[0].2 >= 1000,
        "age from the record's own time: {}",
        r.missing[0].2
    );
    assert!(
        r.missing[1].2 <= 60,
        "no record: the silence counts from the removal itself: {}",
        r.missing[1].2
    );
    let wrapped = seen::receipts(&hr, &removal.hash()).unwrap();
    assert_eq!((wrapped.reported, wrapped.total), (1, 3));
    // an op that is not in the roster is an error, not a zero
    assert!(seen::receipts(&hr, &[9u8; 32]).is_err());
}

// ---- addendum 2 ------------------------------------------------------------------------------

#[test]
fn hooks_file_read_only_with_e2e_feature() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_at(dir.path());
    std::fs::create_dir_all(authkeys::hub_dir(&paths)).unwrap();
    std::fs::write(
        authkeys::hub_dir(&paths).join("e2e-hooks.env"),
        "SSHUB_E2E_TH1_PROBE=on\nOTHER_KEY=bad\n",
    )
    .unwrap();
    std::env::remove_var("SSHUB_E2E_TH1_PROBE");
    std::env::remove_var("OTHER_KEY");
    hub::apply_e2e_hooks_file(&paths);
    assert_eq!(
        std::env::var("OTHER_KEY").ok(),
        None,
        "only SSHUB_E2E_ keys"
    );
    #[cfg(feature = "e2e-hooks")]
    assert_eq!(std::env::var("SSHUB_E2E_TH1_PROBE").as_deref(), Ok("on"));
    #[cfg(not(feature = "e2e-hooks"))]
    assert_eq!(
        std::env::var("SSHUB_E2E_TH1_PROBE").ok(),
        None,
        "no feature, no effect"
    );
    // an absent file is ignored
    hub::apply_e2e_hooks_file(&paths_at(&dir.path().join("none")));
}

#[test]
fn cut_member_line_becomes_goodbye_line_before_serve_exits() {
    let fx = Fx::new();
    fx.sync_all();
    authkeys::render(&fx.hub).unwrap();
    let w = did(&fx.writer);
    assert!(lines_of(&read_rendered(&fx.hub), 0)
        .iter()
        .any(|l| l.contains(&w)));
    // the owner's round delivers the removal; the same serve call must re-render before it returns
    let os = fx.store(&fx.owner_paths, fx.team);
    let cut = roster::build_cut(&os, &fx.owner, &w, false).unwrap();
    roster::append(
        &os,
        &fx.owner,
        OpBody::Team(TeamOp::MemberRemove {
            member: ids::member_id(&fx.team, &fx.writer.public().ed25519_pub),
            cuts: vec![cut],
            basis: fx.gref.clone(),
        }),
    )
    .unwrap();
    drop(os);
    fx.round(&fx.owner, &fx.owner_paths, fx.team);
    let text = read_rendered(&fx.hub);
    assert!(!lines_of(&text, 0).iter().any(|l| l.contains(&w)));
    assert!(lines_of(&text, 2)
        .iter()
        .any(|l| l.contains(&format!("team-goodbye --device {w}\""))));
}

#[test]
fn formats_only_for_admin_askers() {
    let fx = Fx::new();
    fx.sync_all();
    let hr = fx.hub_store(fx.team);
    let (o, w) = (did(&fx.owner), did(&fx.writer));
    // the served rounds recorded each device's format
    let all = seen::formats_for(&hr, &o).unwrap();
    let ids: Vec<&str> = all.iter().map(|f| f.0.as_str()).collect();
    assert!(
        ids.contains(&o.as_str()) && ids.contains(&w.as_str()),
        "{ids:?}"
    );
    assert!(all.iter().all(|f| f.1 == TEAM_FORMAT));
    assert!(
        seen::formats_for(&hr, &w).unwrap().is_empty(),
        "a writer asking gets nothing"
    );
    assert!(seen::formats_for(&hr, &hex16(0x55)).unwrap().is_empty());
}

#[test]
fn seen_accept_reports_per_record() {
    let fx = Fx::new();
    fx.sync_all();
    let hs = fx.hub_store(fx.share_a);
    let w = did(&fx.writer);
    let rec = seen::sign_record(&fx.writer, &fx.share_a, 1, crate::store::now_ts(), &[]);
    let res = seen::accept(&hs, fx.share_a, &w, vec![rec.clone(), rec.clone()]);
    assert_eq!(res.len(), 2);
    assert!(res[0].is_ok());
    assert!(res[1].is_err(), "a replay is refused");
    assert!(seen::accept(&hs, fx.share_a, &did(&fx.owner), vec![rec])
        .remove(0)
        .is_err());
}

#[test]
fn passphrase_env_only_with_e2e_hooks() {
    std::env::set_var("SSHUB_TEAM_HUB_PASSPHRASE", "from the environment");
    #[cfg(feature = "e2e-hooks")]
    assert_eq!(
        hub::passphrase_from_env().as_deref(),
        Some("from the environment")
    );
    #[cfg(not(feature = "e2e-hooks"))]
    assert_eq!(
        hub::passphrase_from_env(),
        None,
        "a release build never reads the environment"
    );
    std::env::remove_var("SSHUB_TEAM_HUB_PASSPHRASE");
}

#[test]
fn passphrase_file_needs_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("pass");
    std::fs::write(&f, "secret words\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        hub::read_passphrase_file(&f).is_err(),
        "group/other readable is refused"
    );
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(hub::read_passphrase_file(&f).unwrap(), "secret words");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&f, &link).unwrap();
    assert!(
        hub::read_passphrase_file(&link).is_err(),
        "a link is not a regular file"
    );
}

#[test]
fn hub_init_restore_genesis_flag_is_validated() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_at(dir.path());
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let good = "ab".repeat(32);
    let cases = [
        // --restore without --genesis
        s(&["init", "--address", "hub.example:2222", "--restore"]),
        // too short, too long, not hex, upper case
        s(&[
            "init",
            "--address",
            "hub.example:2222",
            "--restore",
            "--genesis",
            &good[..62],
        ]),
        s(&[
            "init",
            "--address",
            "hub.example:2222",
            "--restore",
            "--genesis",
            &format!("{good}00"),
        ]),
        s(&[
            "init",
            "--address",
            "hub.example:2222",
            "--restore",
            "--genesis",
            &"zz".repeat(32),
        ]),
        s(&[
            "init",
            "--address",
            "hub.example:2222",
            "--restore",
            "--genesis",
            &good.to_uppercase(),
        ]),
        // --genesis without --restore
        s(&["init", "--address", "hub.example:2222", "--genesis", &good]),
    ];
    for args in cases {
        assert_eq!(hub::main_hub_admin(&paths, &args).unwrap(), 2, "{args:?}");
        assert!(
            !authkeys::hub_dir(&paths).join("claim.hash").exists(),
            "a refused init must create nothing: {args:?}"
        );
    }
}

#[test]
fn the_hub_sends_the_formats_to_an_admin_in_a_roster_round_and_to_nobody_else() {
    let fx = Fx::new();
    fx.sync_all(); // both devices have spoken to the Hub
    let o = did(&fx.owner);
    let w = did(&fx.writer);
    let admin = fx.round(&fx.owner, &fx.owner_paths, fx.team);
    let ids: Vec<&str> = admin.formats.iter().map(|f| f.device.as_str()).collect();
    assert!(
        ids.contains(&o.as_str()) && ids.contains(&w.as_str()),
        "{ids:?}"
    );
    assert!(admin.formats.iter().all(|f| f.format == TEAM_FORMAT));
    let writer = fx.round(&fx.writer, &fx.writer_paths, fx.team);
    assert!(
        writer.formats.is_empty(),
        "a writer is told nothing: {:?}",
        writer.formats
    );
}

#[test]
fn a_crash_between_the_commit_and_the_render_heals_at_the_next_start() {
    let fx = Fx::new();
    fx.sync_all();
    authkeys::render(&fx.hub).unwrap();
    let w = did(&fx.writer);
    let stale = read_rendered(&fx.hub);
    assert!(lines_of(&stale, 0).iter().any(|l| l.contains(&w)));
    // the owner's removal is committed on the Hub...
    let os = fx.store(&fx.owner_paths, fx.team);
    let cut = roster::build_cut(&os, &fx.owner, &w, false).unwrap();
    roster::append(
        &os,
        &fx.owner,
        OpBody::Team(TeamOp::MemberRemove {
            member: ids::member_id(&fx.team, &fx.writer.public().ed25519_pub),
            cuts: vec![cut],
            basis: fx.gref.clone(),
        }),
    )
    .unwrap();
    drop(os);
    fx.round(&fx.owner, &fx.owner_paths, fx.team);
    // ...and the process died before rendering: the file on disk is the stale one
    std::fs::write(
        authkeys::hub_dir(&fx.hub).join("authorized_keys.rendered"),
        &stale,
    )
    .unwrap();
    let _ = std::fs::remove_file(authkeys::hub_dir(&fx.hub).join("authorized_keys.rendered.gen"));
    assert!(lines_of(&read_rendered(&fx.hub), 0)
        .iter()
        .any(|l| l.contains(&w)));
    // what every `team-serve` start does (main_serve): the committed roster renders by itself
    authkeys::render(&fx.hub).unwrap();
    let text = read_rendered(&fx.hub);
    assert!(
        !lines_of(&text, 0).iter().any(|l| l.contains(&w)),
        "member line gone"
    );
    assert!(
        lines_of(&text, 2)
            .iter()
            .any(|l| l.contains(&format!("team-goodbye --device {w}\""))),
        "goodbye line there"
    );
}
