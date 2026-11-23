//! A1 and A6 tests: tables, read accessors, projection hash, `sync_devices` mapping, presets.

use sshub_sync_proto::team::*;

use super::harness::{Actor, W};
use crate::store::LauncherStore;
use crate::team::migrate_team::{migrate_team, DERIVED_TABLES};
use crate::team::roster::{self, MemberState};

const ALL_TABLES: &[&str] = &[
    "team_members",
    "team_grants",
    "team_policy",
    "team_spaces",
    "team_invites",
    "team_hub",
    "team_held",
    "team_owner",
    "team_recovery",
    "team_seen",
    "team_device_format",
    "team_exposure_ack",
    "team_forks",
    "team_pins",
    "team_approved_hops",
    "team_first_seen",
    "team_hub_heads",
];

fn tables(store: &LauncherStore) -> Vec<String> {
    store
        .with_conn(|c| {
            let mut s = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'team\\_%' ESCAPE '\\' ORDER BY name")?;
            let rows = s.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .expect("tables")
}

fn dev_row(w: &W, a: &Actor) -> (String, String, String, String, String) {
    let d = a.device();
    w.store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT role, kind, attendance, status, verified_by FROM sync_devices WHERE device_id = ?1",
                [&d],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        })
        .expect("sync_devices row")
}

#[test]
fn migrate_team_is_idempotent() {
    let store = LauncherStore::open_in_memory().unwrap();
    store.with_conn(migrate_team).unwrap();
    store.with_conn(migrate_team).unwrap();
    let mut want: Vec<String> = ALL_TABLES.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(tables(&store), want);
    for d in DERIVED_TABLES {
        assert!(ALL_TABLES.contains(d));
    }
}

#[test]
fn personal_db_has_no_team_tables() {
    let store = LauncherStore::open_in_memory().unwrap();
    assert_eq!(tables(&store), Vec::<String>::new());
}

#[test]
fn roster_accessors_empty_db() {
    let store = LauncherStore::open_in_memory().unwrap();
    store.with_conn(migrate_team).unwrap();
    assert!(roster::members(&store).unwrap().is_empty());
    assert!(roster::spaces(&store).unwrap().is_empty());
    assert!(roster::space_members(&store).unwrap().is_empty());
    assert!(roster::held(&store).unwrap().is_empty());
    assert!(roster::open_invites(&store, 0).unwrap().is_empty());
    assert!(roster::invite(&store, &DomainId([1; 8])).unwrap().is_none());
    assert!(roster::cut_recently(&store, 1_000, 100).unwrap().is_empty());
    assert!(roster::live_devices(&store).unwrap().is_empty());
    assert_eq!(
        roster::role_of(&store, &"0011223344556677".to_string()).unwrap(),
        None
    );
    let e = roster::policy(&store).unwrap_err().to_string();
    assert!(e.contains("team policy has no"), "{e}");
    let e = roster::hub(&store).unwrap_err().to_string();
    assert!(e.contains("no Hub yet"), "{e}");
}

#[test]
fn projection_hash_ignores_local_tables() {
    let (mut w, owner) = W::roster(Preset::Small);
    let a = w.actor("alice");
    w.add_member(&owner, &a, Role::Writer);
    let before = w.hash();
    w.store
        .with_conn(|c| {
            c.execute("INSERT INTO team_first_seen (host_uid, first_seen) VALUES (X'01', 5)", [])?;
            c.execute("INSERT INTO team_approved_hops (host_uid, approved_at, via) VALUES (X'01', 5, 'p')", [])?;
            c.execute("INSERT INTO team_seen (device_id, counter, ts, heads, sig, received_at) VALUES ('1111111111111111', 1, 2, X'00', X'00', 3)", [])?;
            c.execute("INSERT INTO team_forks (device_id, seq, op_a, op_b) VALUES ('2222222222222222', 4, X'00', X'01')", [])?;
            c.execute("INSERT INTO team_device_format (device_id, team_format, at) VALUES ('3333333333333333', 1, 1)", [])?;
            c.execute("INSERT INTO team_hub_heads (device_id, seq, op_hash) VALUES ('4444444444444444', 1, X'00')", [])?;
            c.execute("UPDATE sync_ops SET received_at = received_at + 5000", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(w.hash(), before);
    let b = w.actor("bob");
    w.add_member(&owner, &b, Role::Reader);
    assert_ne!(w.hash(), before, "a derived change moves the hash");
}

#[test]
fn projection_maps_roles_to_sync_devices() {
    let (mut w, owner) = W::roster(Preset::Small);
    let (adm, wr, rd, gone) = (
        w.actor("adm"),
        w.actor("wr"),
        w.actor("rd"),
        w.actor("gone"),
    );
    w.add_member(&owner, &adm, Role::Admin);
    w.add_member(&owner, &wr, Role::Writer);
    w.add_member(&owner, &rd, Role::Reader);
    w.add_member(&owner, &gone, Role::Writer);
    let cut = w.cut_member(&owner, &gone);
    w.feed_one(&cut);
    let holder = ("holder", "terminal", "attended", "operational", "sas");
    for a in [&owner, &adm, &wr, &rd] {
        let (r, k, at, st, v) = dev_row(&w, a);
        assert_eq!(
            (r.as_str(), k.as_str(), at.as_str(), st.as_str(), v.as_str()),
            holder,
            "{}",
            a.name
        );
    }
    // the relay is a mirror, unattended, operational
    let relay = w.relay.device_id();
    let r: (String, String, String) = w
        .store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT role, attendance, status FROM sync_devices WHERE device_id = ?1",
                [&relay],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(
        r,
        (
            "mirror".to_string(),
            "unattended".to_string(),
            "operational".to_string()
        )
    );
    assert_eq!(dev_row(&w, &gone).3, "revoked");
}

#[test]
fn projection_never_sets_compromised() {
    let (mut w, owner) = W::roster(Preset::Small);
    let a = w.actor("alice");
    w.add_member(&owner, &a, Role::Writer);
    let cut = w.cut_member(&owner, &a);
    w.feed_one(&cut);
    let n: i64 = w
        .store
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM sync_devices WHERE status IN ('compromised','suspect')",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(dev_row(&w, &a).3, "revoked");
    let total: i64 = w
        .store
        .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_devices", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(total, 3, "owner, alice and the relay");
}

#[test]
fn presets_defaults() {
    use crate::team::presets::defaults;
    assert_eq!(defaults(Preset::Solo), (1, 4));
    assert_eq!(defaults(Preset::Small), (1, 4));
    assert_eq!(defaults(Preset::Company), (2, 4));
}

#[test]
fn roster_members_member_name() {
    let (mut w, owner) = W::roster(Preset::Small);
    let (zed, amy, amy2) = (w.actor("zed"), w.actor("amy"), w.actor("amy-laptop"));
    w.add_member(&owner, &zed, Role::Writer);
    w.add_member(&owner, &amy, Role::Writer);
    w.add_device(&amy, &amy2, &amy);
    let rows = roster::members(&w.store).unwrap();
    let second = rows.iter().find(|r| r.device == amy2.device()).unwrap();
    assert_eq!(second.name, "amy-laptop");
    assert_eq!(
        second.member_name, "amy",
        "the member is named after his first device"
    );
    assert_eq!(second.state, MemberState::Active);
    assert_eq!(second.chain_len, 3);
    let names: Vec<&str> = rows.iter().map(|r| r.member_name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "members are sorted by member_name");
    assert_eq!(rows.len(), 4);
}

#[test]
fn cut_recently_window() {
    let (mut w, owner) = W::roster(Preset::Small);
    let a = w.actor("alice");
    w.add_member(&owner, &a, Role::Writer);
    let cut = w.cut_member(&owner, &a);
    w.feed_one(&cut);
    let at = cut.timestamp;
    let inside = roster::cut_recently(&w.store, at + 50, 100).unwrap();
    assert_eq!(inside.len(), 1);
    assert_eq!(inside[0].device, a.device());
    assert_eq!(inside[0].by, owner.device());
    assert_eq!(inside[0].at, at);
    assert_eq!(inside[0].team_name, "team");
    assert!(roster::cut_recently(&w.store, at + 500, 100)
        .unwrap()
        .is_empty());
}

#[test]
fn hub_tip() {
    let (mut w, owner) = W::roster(Preset::Small);
    let h = roster::hub(&w.store).unwrap();
    assert_eq!((h.generation, h.address.as_str()), (1, "hub.test:22"));
    assert_eq!(h.relay, w.relay.device_id());
    let genesis = w.all_ops().pop().unwrap();
    let hub2 = w.actor("hub2");
    let basis = w.grant(&owner);
    let op = w.op(
        &owner,
        TeamOp::HubKey {
            hub: HubRef {
                address: "hub2.test:22".into(),
                ssh_fp: [8; 32],
                generation: 2,
                prev: Some(genesis.hash()),
            },
            relay: hub2.public(),
            basis,
        },
    );
    w.feed_one(&op);
    let h = roster::hub(&w.store).unwrap();
    assert_eq!(
        (h.generation, h.address.as_str(), h.relay.as_str()),
        (2, "hub2.test:22", hub2.device().as_str())
    );
    assert_eq!(h.op, op.hash());
}

#[test]
fn policy_k_eff() {
    let (mut w, owner) = W::roster(Preset::Company);
    let p = roster::policy(&w.store).unwrap();
    assert_eq!(
        (p.k, p.k_eff, p.preset, p.name.as_str()),
        (2, 1, Preset::Company, "team")
    );
    assert_eq!(p.owner, w.member_of(&owner));
    let a = w.actor("a1");
    w.add_member(&owner, &a, Role::Admin);
    let p = roster::policy(&w.store).unwrap();
    assert_eq!((p.k, p.k_eff), (2, 2));
    let (w2, _) = W::roster(Preset::Small);
    let p = roster::policy(&w2.store).unwrap();
    assert_eq!((p.k, p.k_eff), (1, 1));
}

/// `space_create` on a real profile directory: the roster `ShareCreate`, the share database bound to its signer
/// (`share_creator`), and the share log's genesis appended and applied, so the creator can write into the space.
#[test]
fn space_create_leaves_an_applied_genesis_and_the_creator_can_append() {
    use sshub_sync_proto::oplog::{HostFields, OpBody};

    use crate::app::tests::MemoryPasswordStore;
    use crate::credentials::PasswordStore;
    use crate::profile::ProfilePaths;
    use crate::sync::crypto::DeviceIdentity;
    use crate::sync::domain_gate::DomainKind;
    use crate::team::domain;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = ProfilePaths {
        data_root: root.to_path_buf(),
        id: "p1".into(),
        name: "test".into(),
        root: root.to_path_buf(),
        config_file: root.join("config.toml"),
        ssh_config: root.join("ssh_config"),
        compat: false,
    };
    let store = MemoryPasswordStore::default();
    // the team key must exist before the team id (derived from it), so place it where `domain::identity` reads it
    let owner = DeviceIdentity::generate();
    let nonce = [5u8; 16];
    let team = ids::team_id(&owner.public().ed25519_pub, &nonce);
    store
        .set(&format!("team-key:{}", team.hex()), "pw")
        .unwrap();
    let key = domain::team_dir(&paths, &team).join("device.key");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, owner.to_encrypted("pw")).unwrap();
    let id = domain::identity(&paths, &store, &team).unwrap();
    assert_eq!(id.public(), owner.public());

    let roster_db = domain::open(&paths, &team, &team, DomainKind::Roster).unwrap();
    roster::append(
        &roster_db,
        &id,
        OpBody::Team(TeamOp::TeamCreate {
            team,
            nonce,
            name: "team".to_string(),
            preset: Preset::Small,
            k: 1,
            min_format: 1,
            owner: Dev {
                member: ids::member_id(&team, &owner.public().ed25519_pub),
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

    let share = roster::space_create(&paths, &store, &team, "main", CredsMode::None).unwrap();
    let space = domain::open(&paths, &team, &share, DomainKind::Share).unwrap();
    let (state, kind): (String, String) = space
        .with_conn(|c| {
            Ok(
                c.query_row("SELECT state, kind FROM sync_ops WHERE seq = 1", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?,
            )
        })
        .unwrap();
    assert_eq!((state.as_str(), kind.as_str()), ("applied", "ShareCreate"));
    let bound: Vec<u8> = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT value FROM sync_meta WHERE key = 'share_creator'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(bound, id.public().device_id().as_bytes());

    // the creator publishes into the new space
    let host = roster::append(
        &space,
        &id,
        OpBody::HostUpsert {
            host_uid: ids::creator_uid(&id.public().device_id(), 2).unwrap(),
            fields: HostFields {
                name: Some("web".into()),
                address: Some("web.example".into()),
                ..Default::default()
            },
        },
    )
    .unwrap();
    let state: String = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT state FROM sync_ops WHERE op_hash = ?1",
                [&host.hash()[..]],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(state, "applied");

    // the author's own tier B change is his own decision: approved at once, shown on this device, never in
    // his review queue
    let risky = roster::append(
        &space,
        &id,
        OpBody::HostUpsert {
            host_uid: ids::creator_uid(&id.public().device_id(), 3).unwrap(),
            fields: HostFields {
                name: Some("db".into()),
                address: Some("db.example".into()),
                remote_command: Some(Some("tmux attach".into())),
                ..Default::default()
            },
        },
    )
    .unwrap();
    let state: String = space
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT state FROM sync_ops WHERE op_hash = ?1",
                [&risky.hash()[..]],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(state, "approved");
    let row = space.get_host_by_name("db").unwrap().expect("the host row");
    assert_eq!(row.remote_command.as_deref(), Some("tmux attach"));
    assert!(crate::team::review::groups(&space).unwrap().is_empty());

    // a second device of the owner, added to the roster alone (as a recovery does), has no space until an admin of
    // the space adds it with `space_device_add`
    let x = DeviceIdentity::generate();
    let basis = roster_db
        .with_conn(|c| roster::my_grant(c, &id.public().device_id()))
        .unwrap();
    roster::append(
        &roster_db,
        &id,
        OpBody::Team(TeamOp::MemberDeviceAdd {
            member: ids::member_id(&team, &owner.public().ed25519_pub),
            device: x.public(),
            name: "x".into(),
            via_recovery: false,
            basis,
        }),
    )
    .unwrap();
    let xid = x.public().device_id();
    let in_space = |d: &str| {
        roster::space_members(&space)
            .unwrap()
            .iter()
            .any(|r| r.device == d)
    };
    assert!(!in_space(&xid));
    let ops = roster::space_device_add(&paths, &store, &team, &xid).unwrap();
    assert_eq!(ops.len(), 1);
    assert!(in_space(&xid));
    assert!(
        roster::space_device_add(&paths, &store, &team, &xid)
            .unwrap()
            .is_empty(),
        "already in the space"
    );
}
