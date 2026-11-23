//! The shared-host view and the name rules of design 5.4.
//!
//! Fixtures write the rows `settle` would derive (team members, spaces, pins)
//! straight into the team databases, and the share hosts through the store, so
//! no network, Hub, ssh or real keyring is involved.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::params;
use sshub_sync_proto::team::ids::uid_tag;
use sshub_sync_proto::team::DomainId;
use sshub_sync_proto::uid::{uid_hex, Uid};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::{LauncherStore, NewHost, NewHostGroup};
use crate::sync::domain_gate::DomainKind;
use crate::team::view::{
    ambiguous_message, display_name, feature_guard, parse_qualified, resolve_name, shared_hosts,
    NameResolution, SessionTarget,
};
use crate::team::{domain, words};

const TEAM: DomainId = DomainId([1; 8]);
const MARIA: &str = "aaaaaaaaaaaaaaaa";
const BORIS: &str = "bbbbbbbbbbbbbbbb";

fn profile(dir: &Path) -> ProfilePaths {
    ProfilePaths {
        data_root: dir.to_path_buf(),
        id: "test".into(),
        name: "test".into(),
        root: dir.to_path_buf(),
        config_file: dir.join("config.toml"),
        ssh_config: dir.join("ssh_config"),
        compat: true,
    }
}

/// An in-memory credential store whose whole content can be compared.
#[derive(Default)]
struct MemStore(Mutex<BTreeMap<String, String>>);

impl MemStore {
    fn snapshot(&self) -> Vec<(String, String)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

impl PasswordStore for MemStore {
    fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, password: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(key.into(), password.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

fn roster_db(paths: &ProfilePaths) -> LauncherStore {
    domain::open(paths, &TEAM, &TEAM, DomainKind::Roster).unwrap()
}

/// One device of a member; the member's name is his first device's name.
fn add_member(paths: &ProfilePaths, device: &str, member: [u8; 8], name: &str, state: &str) {
    roster_db(paths)
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_members (device_id, member_id, name, role, from_seq, chain_len, \
                 state, added_op, grant_op) VALUES (?1, ?2, ?3, 'writer', 1, 1, ?4, ?5, ?5)",
                params![device, &member[..], name, state, &[0u8; 32][..]],
            )?;
            Ok(())
        })
        .unwrap();
}

/// A space row in the member list; with `with_db` also its database file.
fn add_space(
    paths: &ProfilePaths,
    share: [u8; 8],
    name: &str,
    state: &str,
    with_db: bool,
) -> Option<LauncherStore> {
    roster_db(paths)
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_spaces (share_id, name, creds, op_hash, state) \
                 VALUES (?1, ?2, 'none', ?3, ?4)",
                params![&share[..], name, &[0u8; 32][..], state],
            )?;
            Ok(())
        })
        .unwrap();
    with_db.then(|| domain::open(paths, &TEAM, &DomainId(share), DomainKind::Share).unwrap())
}

/// A host row in a space database whose uid names `creator` (the first 8 bytes
/// are the creator's `uid_tag`), as a host created by that device has.
fn add_host(space: &LauncherStore, new: NewHost, creator: &str) -> (i64, Uid) {
    let id = space.create_host(&new).unwrap().id;
    let mut uid: Uid = [0x77; 16];
    uid[..8].copy_from_slice(&uid_tag(&creator.to_string()).unwrap());
    uid[8..12].copy_from_slice(&(id as u32).to_be_bytes());
    space
        .with_conn(|c| {
            c.execute(
                "UPDATE hosts SET uid = ?1 WHERE id = ?2",
                params![&uid[..], id],
            )?;
            Ok(())
        })
        .unwrap();
    (id, uid)
}

fn simple(space: &LauncherStore, name: &str, creator: &str) -> (i64, Uid) {
    add_host(
        space,
        NewHost::launcher(name, format!("{name}.example")),
        creator,
    )
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// `personal:<name>`, `shared:<space>/<host>`, `ambiguous:<n>` or `none`.
fn tag(res: &NameResolution) -> String {
    match res {
        NameResolution::Personal(n) => format!("personal:{n}"),
        NameResolution::Shared(h) => format!("shared:{}", display_name(h)),
        NameResolution::Ambiguous(v) => format!("ambiguous:{}", v.len()),
        NameResolution::None => "none".into(),
    }
}

/// Maria's team with spaces ops (db1, web1), deploy (web1) and prod (root).
fn fixture_names(dir: &Path) -> ProfilePaths {
    let paths = profile(dir);
    add_member(&paths, MARIA, [1; 8], "Maria", "active");
    for (share, name, hosts) in [
        (10u8, "ops", &["db1", "web1"][..]),
        (11, "deploy", &["web1"][..]),
        (12, "prod", &["root"][..]),
    ] {
        let db = add_space(&paths, [share; 8], name, "active", true).unwrap();
        for host in hosts {
            simple(&db, host, MARIA);
        }
    }
    paths
}

#[test]
fn qualified_name_parse_table() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture_names(dir.path());

    // (typed, personal names, interactive, expected)
    let table: &[(&str, &[&str], bool, &str)] = &[
        ("ops/db1", &[], false, "shared:ops/db1"),
        ("ops/db1", &["web1"], true, "shared:ops/db1"),
        // The whole string `deploy/web1` is not personal, so it is shared; the
        // plain `web1` is the personal alias, even interactively.
        ("deploy/web1", &["web1"], false, "shared:deploy/web1"),
        ("web1", &["web1"], true, "personal:web1"),
        ("web1", &["web1"], false, "personal:web1"),
        // A personal `prod` against the shared host `root` in space `prod`.
        ("prod", &["prod"], true, "personal:prod"),
        ("prod/root", &["prod"], false, "shared:prod/root"),
        // A personal name containing '/' wins on the whole string.
        ("ops/db1", &["ops/db1"], false, "personal:ops/db1"),
        ("ops/db1", &["ops/db1"], true, "personal:ops/db1"),
        // user@host never resolves to a shared host.
        ("user@db1", &[], true, "none"),
        ("root@ops/db1", &[], true, "none"),
        ("ops/db1@x", &[], true, "none"),
        // Unknown names, an unknown space, and the short form off a terminal.
        ("ops/nothing", &[], true, "none"),
        ("nowhere/db1", &[], true, "none"),
        ("db1", &[], false, "none"),
        // Short form, interactive, held by exactly one shared host.
        ("db1", &[], true, "shared:ops/db1"),
        ("root", &[], true, "shared:prod/root"),
        // A personal name beats the short form.
        ("db1", &["db1"], true, "personal:db1"),
        // Held by two spaces: no winner.
        ("web1", &[], true, "ambiguous:2"),
    ];
    for (typed, personal, interactive, want) in table {
        let got = resolve_name(&paths, &names(personal), typed, *interactive);
        assert_eq!(
            &tag(&got),
            want,
            "{typed} personal={personal:?} interactive={interactive}"
        );
    }

    let parse: &[(&str, Option<(&str, &str)>)] = &[
        ("ops/db1", Some(("ops", "db1"))),
        ("db1", None),
        ("user@db1", None),
        ("u@ops/db1", None),
        ("/db1", None),
        ("ops/", None),
        // Split on the FIRST '/'.
        ("a/b/c", Some(("a", "b/c"))),
    ];
    for (typed, want) in parse {
        assert_eq!(parse_qualified(typed), *want, "{typed}");
    }
}

#[test]
fn two_shared_hosts_same_name_resolve_to_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = profile(dir.path());
    add_member(&paths, MARIA, [1; 8], "Maria", "active");
    add_member(&paths, BORIS, [2; 8], "Boris", "active");
    let ops = add_space(&paths, [10; 8], "ops", "active", true).unwrap();
    let dev = add_space(&paths, [11; 8], "dev", "active", true).unwrap();
    let (_, maria_uid) = simple(&ops, "db1", MARIA);
    let (_, boris_uid) = simple(&dev, "db1", BORIS);

    for interactive in [false, true] {
        let res = resolve_name(&paths, &[], "db1", interactive);
        assert!(
            !matches!(res, NameResolution::Shared(_)),
            "interactive={interactive}"
        );
    }
    // a script is told about the clash too, never a bare "not found"
    assert_eq!(tag(&resolve_name(&paths, &[], "db1", false)), "ambiguous:2");
    let NameResolution::Ambiguous(holders) = resolve_name(&paths, &[], "db1", true) else {
        panic!("two holders must be ambiguous");
    };
    let spaces: Vec<&str> = holders.iter().map(|h| h.space_name.as_str()).collect();
    assert_eq!(spaces, ["dev", "ops"]);
    assert_eq!(holders[0].host_uid, boris_uid);
    assert_eq!(holders[1].host_uid, maria_uid);

    // Qualified, each is unique again.
    assert_eq!(
        tag(&resolve_name(&paths, &[], "dev/db1", false)),
        "shared:dev/db1"
    );
    assert_eq!(
        tag(&resolve_name(&paths, &[], "ops/db1", false)),
        "shared:ops/db1"
    );

    assert_eq!(
        ambiguous_message("db1", &holders),
        format!(
            "db1 is ambiguous: dev/db1 ({}) by Boris, ops/db1 ({}) by Maria",
            &uid_hex(&boris_uid)[..8],
            &uid_hex(&maria_uid)[..8]
        )
    );
}

#[test]
fn shared_hop_does_not_resolve_to_personal_row() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture_names(dir.path());
    // The personal list has a `db1` and a `web1`, but no `ops/db1`: a hop or a
    // name `ops/db1` is looked up among personal names by the whole string.
    let personal = names(&["db1", "web1"]);
    assert!(!personal.iter().any(|p| p == "ops/db1"));
    for interactive in [false, true] {
        match resolve_name(&paths, &personal, "ops/db1", interactive) {
            NameResolution::Shared(h) => {
                assert_eq!((h.space_name.as_str(), h.name.as_str()), ("ops", "db1"));
            }
            other => panic!("expected the shared host, got {}", tag(&other)),
        }
    }
}

#[test]
fn shared_host_never_in_transfer() {
    // `SharedHost` has no conversion to a personal row, no local id and no
    // Deref: the compile_fail doctests on the view module pin that. Here the
    // source is checked for the impls that would undo it, and the session
    // target for a shared host carries a domain and a uid only.
    let src = include_str!("../view.rs");
    // Comment lines (the docs say what is NOT there) do not count.
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        "impl From<SharedHost>",
        "impl From<&SharedHost>",
        "impl std::ops::Deref",
        "impl Deref",
        "impl Into<",
        "ManagedHost",
    ] {
        assert!(
            !code.contains(forbidden),
            "view.rs must not contain {forbidden}"
        );
    }
    assert!(src.matches("compile_fail").count() >= 2);

    let target = SessionTarget::Shared {
        domain: DomainId([3; 8]),
        host_uid: [9; 16],
    };
    match target {
        SessionTarget::Shared { domain, host_uid } => {
            assert_eq!((domain, host_uid), (DomainId([3; 8]), [9; 16]));
        }
        SessionTarget::Personal { .. } => unreachable!(),
    }
}

#[test]
fn delete_shared_host_keeps_personal_host_n() {
    let dir = tempfile::tempdir().unwrap();
    let paths = profile(dir.path());
    add_member(&paths, MARIA, [1; 8], "Maria", "active");
    let space = add_space(&paths, [10; 8], "ops", "active", true).unwrap();
    let secrets = MemStore::default();

    // A personal host with local id N and its secret `host:N`.
    let personal = LauncherStore::open_in_memory().unwrap();
    let mine = personal
        .create_host(&NewHost::launcher("db1", "db1.mine.example"))
        .unwrap();
    let key = format!("host:{}", mine.id);
    secrets.set(&key, "correct horse").unwrap();

    // The space's host gets the SAME local row id N in its own database.
    let (shared_id, _) = simple(&space, "db1", MARIA);
    assert_eq!(shared_id, mine.id);
    assert_eq!(shared_hosts(&paths).unwrap().len(), 1);

    space.delete_host(shared_id).unwrap();
    drop(space);

    assert!(shared_hosts(&paths).unwrap().is_empty());
    assert_eq!(secrets.get(&key).unwrap().as_deref(), Some("correct horse"));
    let still = personal
        .get_host(mine.id)
        .unwrap()
        .expect("personal host survives");
    assert_eq!(still.address, "db1.mine.example");
}

#[test]
fn shared_hosts_lists_effective_fields_added_by_and_pin() {
    let dir = tempfile::tempdir().unwrap();
    let paths = profile(dir.path());
    add_member(&paths, MARIA, [1; 8], "Maria", "active");
    // Boris was removed: his hosts keep his name.
    add_member(&paths, BORIS, [2; 8], "Boris", "cut");
    let ops = add_space(&paths, [10; 8], "ops", "active", true).unwrap();
    // Not Applied, and Applied without a database file yet: neither is listed.
    let pending = add_space(&paths, [11; 8], "pending", "pending", true).unwrap();
    simple(&pending, "hidden", MARIA);
    assert!(add_space(&paths, [12; 8], "empty", "active", false).is_none());

    let group = ops
        .create_group(&NewHostGroup {
            name: "web".into(),
            default_port: Some(2222),
            default_username: Some("deploy".into()),
            default_forward_agent: Some(true),
            ..Default::default()
        })
        .unwrap();
    let (_, db1) = add_host(
        &ops,
        NewHost {
            port: None,
            username: None,
            forward_agent: None,
            group_id: Some(group.id),
            label: Some("Primary".into()),
            tags: vec!["prod".into()],
            notes: Some("the main one".into()),
            ..NewHost::launcher("db1", "db1.example")
        },
        MARIA,
    );
    let (_, old) = simple(&ops, "old", BORIS);
    let (_, orphan) = simple(&ops, "orphan", "cccccccccccccccc");

    let pin = [0xAB; 32];
    ops.with_conn(|c| {
        c.execute(
            "INSERT INTO team_pins (host_uid, fp, op_hash) VALUES (?1, ?2, ?3)",
            params![&db1[..], &pin[..], &[0u8; 32][..]],
        )?;
        c.execute(
            "INSERT INTO team_first_seen (host_uid, first_seen) VALUES (?1, 1794492239)",
            params![&db1[..]],
        )?;
        Ok(())
    })
    .unwrap();
    drop(ops);

    let hosts = shared_hosts(&paths).unwrap();
    let by_name = |n: &str| {
        hosts
            .iter()
            .find(|h| h.name == n)
            .unwrap_or_else(|| panic!("{n}"))
    };
    assert_eq!(
        hosts.len(),
        3,
        "{:?}",
        hosts.iter().map(display_name).collect::<Vec<_>>()
    );

    let h = by_name("db1");
    assert_eq!(
        (h.team, h.share, h.host_uid),
        (TEAM, DomainId([10; 8]), db1)
    );
    assert_eq!(h.space_name, "ops");
    assert_eq!(h.added_by, "Maria");
    assert_eq!(h.first_seen, 1_794_492_239);
    // Effective values: the group's defaults fill what the host leaves unset.
    assert_eq!(h.fields.address, "db1.example");
    assert_eq!(h.fields.port, Some(2222));
    assert_eq!(h.fields.username.as_deref(), Some("deploy"));
    assert_eq!(h.fields.forward_agent, Some(true));
    assert_eq!(h.fields.transport.as_deref(), Some("ssh"));
    assert_eq!(h.fields.label.as_deref(), Some("Primary"));
    assert_eq!(h.fields.tags, ["prod"]);
    assert_eq!(h.fields.notes.as_deref(), Some("the main one"));
    assert_eq!(h.fields.pin, Some(pin));

    let h = by_name("old");
    assert_eq!((h.host_uid, h.added_by.as_str()), (old, "Boris"));
    assert_eq!(h.first_seen, 0);
    assert_eq!(h.fields.pin, None);
    assert_eq!(h.fields.port, Some(22));

    let h = by_name("orphan");
    assert_eq!((h.host_uid, h.added_by.as_str()), (orphan, "unknown"));
}

#[test]
fn shared_host_leaves_personal_keyring_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture_names(dir.path());
    let secrets = MemStore::default();
    secrets.set("host:1", "pw one").unwrap();
    secrets.set("host:2", "pw two").unwrap();
    secrets.set("identity:1", "key pass").unwrap();
    let before = secrets.snapshot();

    // Neither function takes a store: nothing in them can reach one.
    let hosts = shared_hosts(&paths).unwrap();
    assert_eq!(hosts.len(), 4);
    let personal = names(&["web1"]);
    for (typed, interactive) in [
        ("ops/db1", false),
        ("db1", true),
        ("web1", true),
        ("x@y", true),
    ] {
        let _ = resolve_name(&paths, &personal, typed, interactive);
    }
    assert!(feature_guard(&paths, &personal, "ops/db1", "tunnels").is_err());

    assert_eq!(secrets.snapshot(), before);
    assert_eq!(before.len(), 3);
}

#[test]
fn feature_guard_refuses_team_servers_only() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture_names(dir.path());
    let personal = names(&["web1", "ops/db1"]);
    let off = words::team_feature_off("tunnels");
    // Qualified shared name: refused. Ambiguous: refused (cannot be personal).
    assert_eq!(
        feature_guard(&paths, &[], "ops/db1", "tunnels"),
        Err(off.clone())
    );
    assert_eq!(
        feature_guard(&paths, &[], "deploy/web1", "tunnels"),
        Err(off)
    );
    // A personal name wins on the whole string; unknown and short names pass
    // through to the personal lookup.
    assert_eq!(
        feature_guard(&paths, &personal, "ops/db1", "tunnels"),
        Ok(())
    );
    assert_eq!(feature_guard(&paths, &personal, "web1", "tunnels"), Ok(()));
    assert_eq!(feature_guard(&paths, &[], "db1", "tunnels"), Ok(()));
    assert_eq!(
        feature_guard(&paths, &[], "user@ops/db1", "tunnels"),
        Ok(())
    );
}
