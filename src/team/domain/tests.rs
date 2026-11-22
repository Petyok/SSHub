//! Tests of the team database and key layout (plan 3.5, P1).

use super::*;
use crate::app::tests::MemoryPasswordStore;
use crate::sync::oplog::merge::{insert_op, State};
use sshub_sync_proto::oplog::{Op, OpBody};
use sshub_sync_proto::team::{CredsMode, Dev, GrantRef, TeamOp};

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

fn tid(n: u8) -> DomainId {
    DomainId([n; 8])
}

fn share_create_op(share: DomainId, state: State, store: &LauncherStore) {
    let id = DeviceIdentity::from_seed(&[5; 32], "sshub/team/test/v1");
    let dev = Dev {
        member: tid(9),
        device: id.public(),
        name: "a".into(),
    };
    let op = Op {
        device_id: id.public().device_id(),
        seq: 1,
        lamport: 1,
        prev_hash: [0; 32],
        timestamp: 1,
        epoch: 0,
        domain: Some(tid(1).0),
        alg: crate::sync::crypto::ALG_CURRENT,
        body: OpBody::Team(TeamOp::ShareCreate {
            share,
            nonce: [0; 16],
            name: "main".into(),
            creds: CredsMode::None,
            relay: id.public(),
            creator: dev,
            basis: GrantRef {
                op: [0; 32],
                device: id.public().device_id(),
            },
        }),
        signature: [0; 64],
    };
    store
        .with_conn(|c| insert_op(c, &op, state, None, false, 1))
        .unwrap();
}

#[test]
fn open_creates_a_private_wal_database_with_its_meta() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let (team, share) = (tid(1), tid(2));
    let roster = open(&p, &team, &team, DomainKind::Roster).unwrap();
    let space = open(&p, &team, &share, DomainKind::Share).unwrap();
    let r = team_dir(&p, &team).join("roster.db");
    let s = team_dir(&p, &team).join(format!("share-{}.db", share.hex()));
    assert!(r.exists() && s.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&r), 0o600);
        assert_eq!(mode(&s), 0o600);
        assert_eq!(mode(r.parent().unwrap()), 0o700);
    }
    let mode: String = roster
        .with_conn(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(mode, "wal");
    assert_eq!(
        space.with_conn(crate::sync::domain_gate::kind_of).unwrap(),
        (DomainKind::Share, Some(share))
    );
    assert_eq!(
        roster.with_conn(crate::sync::domain_gate::kind_of).unwrap(),
        (DomainKind::Roster, Some(team))
    );
    // list and teams read the layout
    assert_eq!(teams(&p).unwrap(), vec![team]);
    assert_eq!(
        list(&p, &team).unwrap(),
        vec![(team, DomainKind::Roster), (share, DomainKind::Share)]
    );
    // reopening is idempotent
    open(&p, &team, &team, DomainKind::Roster).unwrap();
}

#[test]
fn open_refuses_a_file_whose_meta_differs_and_wrong_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let (team, share) = (tid(1), tid(2));
    let space = open(&p, &team, &share, DomainKind::Share).unwrap();
    drop(space);
    // another team's id on the same file name
    let src = team_dir(&p, &team).join(format!("share-{}.db", share.hex()));
    let other = tid(3);
    let dst_dir = team_dir(&p, &other);
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::copy(&src, dst_dir.join(format!("share-{}.db", share.hex()))).unwrap();
    let e = open(&p, &other, &share, DomainKind::Share)
        .err()
        .unwrap()
        .to_string();
    assert!(e.contains("belongs to another team"), "{e}");
    assert!(
        open(&p, &team, &share, DomainKind::Roster).is_err(),
        "roster id is the team id"
    );
    assert!(
        open(&p, &team, &team, DomainKind::Share).is_err(),
        "a space id differs from the team id"
    );
    assert!(open(&p, &team, &team, DomainKind::Personal).is_err());
}

#[test]
fn open_share_needs_an_applied_share_create_in_the_roster() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let (team, share) = (tid(1), tid(2));
    let roster = open(&p, &team, &team, DomainKind::Roster).unwrap();
    assert!(
        open_share(&p, &team, &share, &roster).is_err(),
        "empty roster"
    );
    share_create_op(share, State::Void, &roster);
    assert!(
        open_share(&p, &team, &share, &roster).is_err(),
        "a void ShareCreate is not a space"
    );
    let roster2 = open(&p, &team, &team, DomainKind::Roster).unwrap();
    assert!(
        open_share(&p, &team, &tid(7), &roster2).is_err(),
        "another share id"
    );
    let dir2 = tempfile::tempdir().unwrap();
    let p2 = paths(dir2.path());
    let roster3 = open(&p2, &team, &team, DomainKind::Roster).unwrap();
    share_create_op(share, State::Applied, &roster3);
    let space = open_share(&p2, &team, &share, &roster3).unwrap();
    let genesis: Vec<u8> = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT value FROM sync_meta WHERE key = 'genesis'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let want: Vec<u8> = roster3
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT op_hash FROM sync_ops WHERE kind = 'ShareCreate'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(genesis, want);
    // the space's root is the device that signed the roster's ShareCreate, and only that one
    let creator: Vec<u8> = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT value FROM sync_meta WHERE key = 'share_creator'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let signer: String = roster3
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT device_id FROM sync_ops WHERE kind = 'ShareCreate'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(creator, signer.as_bytes());
    // a freshly opened space already carries the roster's active devices (none in this roster)
    let listed: Vec<u8> = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT value FROM sync_meta WHERE key = 'share_roster_devices'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(listed, b"[]");
    // a share opened raw has no creator, so its genesis stays void
    let raw = open(&p2, &team, &tid(9), DomainKind::Share).unwrap();
    let none: i64 = raw
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM sync_meta WHERE key = 'share_creator'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(none, 0);
}

#[test]
fn team_and_hub_keys_have_their_own_file_and_passphrase_entry() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let store = MemoryPasswordStore::default();
    let personal = crate::sync::identity_store::load_or_init_identity(&p, &store).unwrap();
    let team = tid(1);
    let a = identity(&p, &store, &team).unwrap();
    let hub = hub_identity(&p, &store).unwrap();
    assert_eq!(a.public(), identity(&p, &store, &team).unwrap().public());
    assert_eq!(hub.public(), hub_identity(&p, &store).unwrap().public());
    let ids = [
        personal.public().device_id(),
        a.public().device_id(),
        hub.public().device_id(),
    ];
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    assert!(store.get("team-key:0101010101010101").unwrap().is_some());
    assert!(store.get("team-hub-key").unwrap().is_some());
    assert!(team_dir(&p, &team).join("device.key").exists());
    assert!(dir.path().join("team-hub").join("device.key").exists());
    // another team gets another key
    assert_ne!(
        identity(&p, &store, &tid(2)).unwrap().public().device_id(),
        ids[1]
    );
    // a missing team passphrase never regenerates
    let other = MemoryPasswordStore::default();
    assert!(identity(&p, &other, &team)
        .unwrap_err()
        .to_string()
        .contains("passphrase is missing"));
}

#[test]
fn forget_removes_the_team_directory_the_entry_and_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let store = MemoryPasswordStore::default();
    let (team, keep) = (tid(1), tid(2));
    for t in [team, keep] {
        open(&p, &t, &t, DomainKind::Roster).unwrap();
        identity(&p, &store, &t).unwrap();
        let logs = p.root.join("logs").join("team").join(t.hex());
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("s.log"), b"x").unwrap();
    }
    forget(&p, &store, &team).unwrap();
    assert!(!team_dir(&p, &team).exists());
    assert!(!p.root.join("logs/team").join(team.hex()).exists());
    assert!(store.get(&team_key_entry(&team)).unwrap().is_none());
    // the other team is untouched
    assert!(team_dir(&p, &keep).join("roster.db").exists());
    assert!(store.get(&team_key_entry(&keep)).unwrap().is_some());
    assert_eq!(teams(&p).unwrap(), vec![keep]);
    // forgetting again is fine
    forget(&p, &store, &team).unwrap();
}

#[test]
fn load_or_init_identity_at_keeps_files_and_entries_apart() {
    let dir = tempfile::tempdir().unwrap();
    let p = paths(dir.path());
    let store = MemoryPasswordStore::default();
    let a = dir.path().join("a.key");
    let b = dir.path().join("b.key");
    let ia = load_or_init_identity_at(&p, &a, "entry-a", &store).unwrap();
    let ib = load_or_init_identity_at(&p, &b, "entry-b", &store).unwrap();
    assert_ne!(ia.public().device_id(), ib.public().device_id());
    assert_eq!(
        load_or_init_identity_at(&p, &a, "entry-a", &store)
            .unwrap()
            .public(),
        ia.public()
    );
    // the wrong entry for a file is an error, not a new key
    assert!(load_or_init_identity_at(&p, &a, "entry-b", &store).is_err());
    assert!(
        store
            .get(crate::sync::identity_store::KEY_NAME)
            .unwrap()
            .is_none(),
        "personal entry untouched"
    );
}
