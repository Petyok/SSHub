//! The recovery use on real profile directories ("machines"): the lost-laptop recovery cuts the old device and
//! holds the new one at writer level (another admin exists), the phrase is burned for every machine that has the
//! roster, and a live device vetoes a thief's recovery cut with `RecoveryReject`.

use sshub_sync_proto::oplog::{Op, OpBody};
use sshub_sync_proto::team::*;

use crate::app::tests::MemoryPasswordStore;
use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::team::domain;
use crate::team::recovery::{
    generate_phrase, mem_available_kib, recovery_cuts_of, register, reject_cuts, use_phrase_local,
    UseOpts,
};
use crate::team::roster::{self, MemberState, RemoveOpts};

fn paths(root: &std::path::Path) -> ProfilePaths {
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

/// Every op of a roster database, oldest first.
fn ops_of(db: &LauncherStore) -> Vec<Op> {
    let mut ops: Vec<Op> = db
        .with_conn(|c| {
            let mut s = c.prepare("SELECT canonical, signature FROM sync_ops")?;
            let rows = s
                .query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
        .into_iter()
        .map(|(c, s)| Op::from_canonical(&c, s.try_into().unwrap()).unwrap())
        .collect();
    ops.sort_by_key(|o| (o.lamport, o.device_id.clone(), o.seq));
    ops
}

/// Feeds `from`'s ops to `to` (duplicates are fine): one sync, both ways when called twice.
fn pull(to: &LauncherStore, from: &LauncherStore) {
    for op in ops_of(from) {
        let _ = to.sync_ingest(op);
    }
}

/// A machine with a copy of the roster `from` holds (what `recovery_attach` leaves).
fn machine(
    root: &std::path::Path,
    team: &TeamId,
    from: &LauncherStore,
) -> (ProfilePaths, MemoryPasswordStore) {
    let p = paths(root);
    let db = domain::open(&p, team, team, DomainKind::Roster).unwrap();
    for op in ops_of(from) {
        db.sync_ingest(op).unwrap();
    }
    (p, MemoryPasswordStore::default())
}

fn low_memory() -> bool {
    mem_available_kib().is_some_and(|k| k < 2 * 1024 * 1024)
}

struct World {
    pa: ProfilePaths,
    sa: MemoryPasswordStore,
    roster_a: LauncherStore,
    team: TeamId,
    member: MemberId,
    old: String,
    phrase: Vec<String>,
    /// The second admin's machine (a real profile that holds the roster and the space) and the space.
    pb: ProfilePaths,
    sb: MemoryPasswordStore,
    share: ShareId,
}

/// Machine A: the owner with a second admin, a saved phrase.
fn world(da: &std::path::Path) -> World {
    world_with(da, true)
}

/// `with_admin`: a second admin (bea, a space admin on her own machine); without, the owner is alone.
fn world_with(da: &std::path::Path, with_admin: bool) -> World {
    let pa = paths(da);
    let sa = MemoryPasswordStore::default();
    let owner = DeviceIdentity::generate();
    let nonce = [5u8; 16];
    let team = ids::team_id(&owner.public().ed25519_pub, &nonce);
    sa.set(&format!("team-key:{}", team.hex()), "pw").unwrap();
    let key = domain::team_dir(&pa, &team).join("device.key");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, owner.to_encrypted("pw")).unwrap();
    let id = domain::identity(&pa, &sa, &team).unwrap();
    let roster_a = domain::open(&pa, &team, &team, DomainKind::Roster).unwrap();
    let member = ids::member_id(&team, &owner.public().ed25519_pub);
    roster::append(
        &roster_a,
        &id,
        OpBody::Team(TeamOp::TeamCreate {
            team,
            nonce,
            name: "team".to_string(),
            preset: Preset::Small,
            k: 1,
            min_format: 1,
            owner: Dev {
                member,
                device: owner.public(),
                name: "owner".to_string(),
            },
            relay: DeviceIdentity::generate().public(),
            hub: HubRef {
                address: "hub.test:22".to_string(),
                ssh_fp: [7u8; 32],
                generation: 1,
                prev: None,
            },
        }),
    )
    .unwrap();
    // bea: a real machine of her own (her key is placed like the owner's)
    let adm = DeviceIdentity::generate();
    let pbea = paths(&da.with_file_name("bea"));
    let sbea = MemoryPasswordStore::default();
    sbea.set(&format!("team-key:{}", team.hex()), "pw").unwrap();
    let bkey = domain::team_dir(&pbea, &team).join("device.key");
    std::fs::create_dir_all(bkey.parent().unwrap()).unwrap();
    std::fs::write(&bkey, adm.to_encrypted("pw")).unwrap();
    if with_admin {
        let basis = roster_a
            .with_conn(|c| roster::my_grant(c, &id.public().device_id()))
            .unwrap();
        roster::append(
            &roster_a,
            &id,
            OpBody::Team(TeamOp::MemberAdd {
                member: ids::member_id(&team, &adm.public().ed25519_pub),
                device: adm.public(),
                name: "bea".to_string(),
                role: Role::Admin,
                invite: None,
                spaces: Vec::new(),
                basis,
            }),
        )
        .unwrap();
    }
    // the space, with bea as a space admin
    let share = roster::space_create(&pa, &sa, &team, "main", CredsMode::None).unwrap();
    let sdb = domain::open_share(&pa, &team, &share, &roster_a).unwrap();
    if with_admin {
        let share_basis =
            crate::team::invite::signer_basis(&sdb, &id.public().device_id()).unwrap();
        roster::append(
            &sdb,
            &id,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share,
                members: vec![ShareMember {
                    member: ids::member_id(&team, &adm.public().ed25519_pub),
                    device: adm.public(),
                    name: "bea".to_string(),
                    role: Role::Admin,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: sdb.sync_state_hash().unwrap(),
                rotate: None,
                pending_rewrap: Vec::new(),
                history_links: Vec::new(),
                grants: Vec::new(),
                basis: share_basis,
            }),
        )
        .unwrap();
    }
    let phrase = generate_phrase();
    register(&pa, &sa, &team, &phrase).unwrap();
    World {
        pb: pbea,
        sb: sbea,
        share,
        pa,
        sa,
        roster_a,
        team,
        member,
        old: id.public().device_id(),
        phrase,
    }
}

#[test]
fn lost_laptop_recovery_cuts_the_old_device_holds_the_new_one_and_burns_the_phrase() {
    if low_memory() {
        eprintln!("skipped: MemAvailable is below 2 GiB");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let w = world(&dir.path().join("a"));
    // machine B: nothing but the phrase and the roster; it uses the phrase and cuts the lost device
    let (pb, sb) = machine(&dir.path().join("b"), &w.team, &w.roster_a);
    let (used, _rec) = use_phrase_local(
        &pb,
        &sb,
        &w.team,
        &w.member,
        &w.phrase,
        &UseOpts {
            cut: vec![w.old.clone()],
            new_phrase: None,
        },
    )
    .unwrap();
    let roster_b = domain::open(&pb, &w.team, &w.team, DomainKind::Roster).unwrap();
    let rows = roster::members(&roster_b).unwrap();
    let row = |d: &str| rows.iter().find(|r| r.device == d).unwrap();
    // design 4.3 (3): writer level at once, the owner role stays Held while another admin exists
    assert_eq!(row(&used.new_device).role, Role::Writer);
    assert_eq!(row(&used.new_device).state, MemberState::Held);
    assert_eq!(
        row(&w.old).state,
        MemberState::Cut,
        "the lost device is cut"
    );

    // machine C has what B now holds: the phrase is burned
    let (pc, sc) = machine(&dir.path().join("c"), &w.team, &roster_b);
    let again = use_phrase_local(&pc, &sc, &w.team, &w.member, &w.phrase, &UseOpts::default());
    let Err(e) = again else {
        panic!("a second use is refused");
    };
    let err = format!("{e:#}");
    assert!(err.contains("not registered"), "{err}");
}

/// A thief with the phrase cuts the owner's live device; the live device vetoes with `team recovery reject`
/// (explicit), the cut is void everywhere, the device is active again, and a sibling cuts the thief's device alone.
#[test]
fn live_device_vetoes_a_recovery_cut_and_a_sibling_cuts_the_recovery_device() {
    if low_memory() {
        eprintln!("skipped: MemAvailable is below 2 GiB");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let w = world(&dir.path().join("a"));
    let (pb, sb) = machine(&dir.path().join("b"), &w.team, &w.roster_a);
    let (thief, _rec) = use_phrase_local(
        &pb,
        &sb,
        &w.team,
        &w.member,
        &w.phrase,
        &UseOpts {
            cut: vec![w.old.clone()],
            new_phrase: None,
        },
    )
    .unwrap();
    let roster_b = domain::open(&pb, &w.team, &w.team, DomainKind::Roster).unwrap();

    // the live device hears about it (a sync from the Hub) and is cut in its own view
    pull(&w.roster_a, &roster_b);
    let state_of = |db: &LauncherStore, d: &str| {
        roster::members(db)
            .unwrap()
            .into_iter()
            .find(|r| r.device == d)
            .unwrap()
            .state
    };
    assert_eq!(state_of(&w.roster_a, &w.old), MemberState::Cut);
    let id = domain::identity(&w.pa, &w.sa, &w.team).unwrap();
    let me = id.public().device_id();
    let listed = recovery_cuts_of(&w.roster_a, &me).unwrap();
    assert_eq!(
        listed.len(),
        1,
        "the status line has one recovery cut to show"
    );

    // the veto is explicit: nothing happened until the verb runs
    let ops = reject_cuts(&w.pa, &w.sa, &w.team).unwrap();
    assert_eq!(ops.len(), 1);
    assert!(matches!(
        ops[0].body,
        OpBody::Team(TeamOp::RecoveryReject { cut_hash }) if cut_hash == listed[0].op
    ));
    assert_eq!(
        state_of(&w.roster_a, &w.old),
        MemberState::Active,
        "the cut is void"
    );
    assert!(recovery_cuts_of(&w.roster_a, &me).unwrap().is_empty());
    assert!(
        reject_cuts(&w.pa, &w.sa, &w.team).unwrap().is_empty(),
        "nothing left to reject"
    );

    // after the next sync the thief's machine agrees: the owner's device is active again, the added device is held
    pull(&roster_b, &w.roster_a);
    assert_eq!(state_of(&roster_b, &w.old), MemberState::Active);
    assert_eq!(state_of(&roster_b, &thief.new_device), MemberState::Held);

    // rule (d): a sibling cuts the recovery-added device alone
    roster::remove_device(
        &w.pa,
        &w.sa,
        &w.team,
        &w.member,
        &thief.new_device,
        RemoveOpts {
            confirmed_stale: true,
        },
    )
    .unwrap();
    assert_eq!(state_of(&w.roster_a, &thief.new_device), MemberState::Cut);
    pull(&roster_b, &w.roster_a);
    assert_eq!(state_of(&roster_b, &thief.new_device), MemberState::Cut);
    assert_eq!(state_of(&roster_b, &w.old), MemberState::Active);
}

/// The held case (another admin exists): the recovered device has the roster but no space; the space admin adds it
/// with `space_device_add` and after one sync the device is in the space.
#[test]
fn held_recovery_device_is_in_no_space_until_an_admin_adds_it() {
    if low_memory() {
        eprintln!("skipped: MemAvailable is below 2 GiB");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let w = world(&dir.path().join("a"));
    let (pt, st) = machine(&dir.path().join("t"), &w.team, &w.roster_a);
    let (used, _rec) = use_phrase_local(
        &pt,
        &st,
        &w.team,
        &w.member,
        &w.phrase,
        &UseOpts {
            cut: vec![w.old.clone()],
            new_phrase: None,
        },
    )
    .unwrap();
    let roster_t = domain::open(&pt, &w.team, &w.team, DomainKind::Roster).unwrap();
    // the recovered machine has no space: the Hub would not admit it, so no share database is synced
    assert!(domain::list(&pt, &w.team)
        .unwrap()
        .iter()
        .all(|(d, _)| *d != w.share));

    // bea's machine: the roster (with the recovery) and the space she administers
    let roster_b = domain::open(&w.pb, &w.team, &w.team, DomainKind::Roster).unwrap();
    pull(&roster_b, &w.roster_a);
    pull(&roster_b, &roster_t);
    let share_a = domain::open(&w.pa, &w.team, &w.share, DomainKind::Share).unwrap();
    let share_b = domain::open_share(&w.pb, &w.team, &w.share, &roster_b).unwrap();
    pull(&share_b, &share_a);
    let ops = roster::space_device_add(&w.pb, &w.sb, &w.team, &used.new_device).unwrap();
    assert_eq!(ops.len(), 1);
    let rows = roster::space_members(&share_b).unwrap();
    let r = rows.iter().find(|r| r.device == used.new_device).unwrap();
    assert_eq!(r.role, Role::Writer);
    assert_eq!(r.state, MemberState::Active);

    // after one sync the recovered machine holds the space and its own membership
    let share_t = domain::open_share(&pt, &w.team, &w.share, &roster_t).unwrap();
    pull(&share_t, &share_b);
    assert!(roster::space_members(&share_t)
        .unwrap()
        .iter()
        .any(|r| r.device == used.new_device && r.state == MemberState::Active));
}

/// Design 4.3 rule (d): an ADMIN (bea) cuts the recovery-added device of the OWNER member alone, although the owner
/// member is protected from every other cut.
#[test]
fn an_admin_cuts_the_owners_recovery_added_device_alone() {
    if low_memory() {
        eprintln!("skipped: MemAvailable is below 2 GiB");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let w = world(&dir.path().join("a"));
    let (pt, st) = machine(&dir.path().join("t"), &w.team, &w.roster_a);
    let (thief, _rec) =
        use_phrase_local(&pt, &st, &w.team, &w.member, &w.phrase, &UseOpts::default()).unwrap();
    let roster_t = domain::open(&pt, &w.team, &w.team, DomainKind::Roster).unwrap();
    let roster_b = domain::open(&w.pb, &w.team, &w.team, DomainKind::Roster).unwrap();
    pull(&roster_b, &w.roster_a);
    pull(&roster_b, &roster_t);
    roster::remove_device(
        &w.pb,
        &w.sb,
        &w.team,
        &w.member,
        &thief.new_device,
        RemoveOpts {
            confirmed_stale: true,
        },
    )
    .unwrap();
    let state = |d: &str| {
        roster::members(&roster_b)
            .unwrap()
            .into_iter()
            .find(|r| r.device == d)
            .unwrap()
            .state
    };
    assert_eq!(state(&thief.new_device), MemberState::Cut);
    assert_eq!(
        state(&w.old),
        MemberState::Active,
        "the owner's own device stands"
    );
    // her cut of the owner's ORIGINAL device is refused
    let refused = roster::remove_device(
        &w.pb,
        &w.sb,
        &w.team,
        &w.member,
        &w.old,
        RemoveOpts {
            confirmed_stale: true,
        },
    );
    assert!(refused.is_err());
}

/// Solo owner (no other admin) loses his only device: after the recovery the restored owner device adds itself to
/// the space (Q8) and, after one sync, holds the space and its host.
#[test]
fn solo_owner_recovery_rejoins_the_space_by_itself() {
    if low_memory() {
        eprintln!("skipped: MemAvailable is below 2 GiB");
        return;
    }
    use crate::team::recovery::self_add_spaces;
    use sshub_sync_proto::oplog::HostFields;
    let dir = tempfile::tempdir().unwrap();
    let w = world_with(&dir.path().join("a"), false);
    // a host in the space, published by the owner's (lost) device
    let id_a = domain::identity(&w.pa, &w.sa, &w.team).unwrap();
    let share_a = domain::open(&w.pa, &w.team, &w.share, DomainKind::Share).unwrap();
    let host_uid = ids::creator_uid(&id_a.public().device_id(), 2).unwrap();
    roster::append(
        &share_a,
        &id_a,
        OpBody::HostUpsert {
            host_uid,
            fields: HostFields {
                name: Some("keep1".into()),
                address: Some("keep1.example".into()),
                ..Default::default()
            },
        },
    )
    .unwrap();

    // machine T: the phrase and the roster; the old device is cut, the owner role is restored at once
    let (pt, st) = machine(&dir.path().join("t"), &w.team, &w.roster_a);
    let (used, _rec) = use_phrase_local(
        &pt,
        &st,
        &w.team,
        &w.member,
        &w.phrase,
        &UseOpts {
            cut: vec![w.old.clone()],
            new_phrase: None,
        },
    )
    .unwrap();
    let roster_t = domain::open(&pt, &w.team, &w.team, DomainKind::Roster).unwrap();
    let row = roster::members(&roster_t)
        .unwrap()
        .into_iter()
        .find(|r| r.device == used.new_device)
        .unwrap();
    assert_eq!((row.role, row.state), (Role::Owner, MemberState::Active));

    // the first round reads the space (what the Hub's admit exception allows), then T signs its own add
    let share_t = domain::open_share(&pt, &w.team, &w.share, &roster_t).unwrap();
    pull(&share_t, &share_a);
    let new = domain::identity(&pt, &st, &w.team).unwrap();
    assert!(self_add_spaces(&pt, &new, &w.team, &used.new_device).unwrap());
    let in_space = |db: &LauncherStore| {
        roster::space_members(db).unwrap().into_iter().any(|r| {
            r.device == used.new_device && r.role == Role::Admin && r.state == MemberState::Active
        })
    };
    assert!(
        in_space(&share_t),
        "the restored device is a space admin on its own machine"
    );
    assert!(
        share_t.get_host_by_name("keep1").unwrap().is_some(),
        "and holds the host"
    );
    // delivery: a Hub-like copy of the space (machine A's store) learns the roster first (its settle writes the
    // `share_roster_devices` input into the space), then ingests the unknown author's self-add through the real
    // ingest path: it is applied there too, with no other admin involved
    pull(&w.roster_a, &roster_t);
    let share_copy = domain::open(&w.pa, &w.team, &w.share, DomainKind::Share).unwrap();
    pull(&share_copy, &share_t);
    assert!(
        in_space(&share_copy),
        "the self-add is applied on a second store"
    );
}
