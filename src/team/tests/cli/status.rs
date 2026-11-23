//! `team status`: the JSON shape and the four verdicts. The fixtures write the
//! rows `settle` would derive (member list, policy, spaces) straight into the
//! team databases, plus `<team_dir>/last_round.json` as the sync client leaves
//! it; no Hub, no keyring, no network.

use std::path::Path;

use rusqlite::params;
use sshub_sync_proto::team::DomainId;

use crate::profile::ProfilePaths;
use crate::store::{LauncherStore, NewHost};
use crate::sync::domain_gate::DomainKind;
use crate::team::status::{
    collect_for, DeviceStatus, MissingDevice, ReceiptStatus, RollbackNotice, SpaceStatus,
    TeamStatus, TeamStatusTeam, Verdict,
};
use crate::team::words::fmt_time;
use crate::team::{client, domain, roster};

const TEAM: DomainId = DomainId([1; 8]);
const SPACE: DomainId = DomainId([3; 8]);
const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const MARIA: &str = "aaaaaaaaaaaaaaaa";
const BORIS: &str = "bbbbbbbbbbbbbbbb";
const PAVEL: &str = "cccccccccccccccc";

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

fn roster_db(paths: &ProfilePaths) -> LauncherStore {
    domain::open(paths, &TEAM, &TEAM, DomainKind::Roster).unwrap()
}

/// Acme: Maria owner, Boris admin, Pavel writer (one device each), one space
/// "main" with two hosts and one waiting item, and an admin report 3 days old.
/// `pavel_cut` removes Pavel's device on behalf of Boris at `NOW - DAY`.
fn fixture(dir: &Path, pavel_cut: bool) -> ProfilePaths {
    let paths = profile(dir);
    let store = roster_db(&paths);
    store
        .with_conn(|c| {
            for (k, v) in [
                ("name", "Acme"),
                ("preset", "small"),
                ("k", "2"),
                ("min_format", "1"),
                ("owner", "0101010101010101"),
            ] {
                c.execute(
                    "INSERT INTO team_policy (key, value) VALUES (?1, ?2)",
                    params![k, v],
                )?;
            }
            let cut_op = [9u8; 32];
            for (device, member, name, role, state) in [
                (MARIA, [1u8; 8], "Maria", "owner", "active"),
                (BORIS, [2u8; 8], "Boris", "admin", "active"),
                (
                    PAVEL,
                    [4u8; 8],
                    "Pavel",
                    "writer",
                    if pavel_cut { "cut" } else { "active" },
                ),
            ] {
                let cut = (state == "cut").then_some(NOW - DAY);
                c.execute(
                    "INSERT INTO team_members (device_id, member_id, name, role, from_seq, \
                     chain_len, state, cut_op, cut_at, added_op, grant_op) \
                     VALUES (?1, ?2, ?3, ?4, 1, 1, ?5, ?6, ?7, ?8, ?8)",
                    params![
                        device,
                        &member[..],
                        name,
                        role,
                        state,
                        cut.map(|_| &cut_op[..]),
                        cut,
                        &[0u8; 32][..]
                    ],
                )?;
                c.execute(
                    "INSERT INTO sync_devices (device_id, ed25519, x25519, mlkem, name, role, \
                     attendance) VALUES (?1, ?2, ?2, ?2, ?3, 'holder', 'attended')",
                    params![device, &[5u8; 32][..], format!("{name} laptop")],
                )?;
            }
            // The cutting op, as the goodbye door reads it.
            c.execute(
                "INSERT INTO sync_ops (op_hash, device_id, seq, lamport, prev_hash, epoch, \
                 canonical, signature, kind, timestamp, state, received_at) \
                 VALUES (?1, ?2, 1, 1, ?3, 0, x'01', x'02', 'MemberRemove', ?4, 'applied', ?4)",
                params![&cut_op[..], BORIS, &[0u8; 32][..], NOW - DAY],
            )?;
            c.execute(
                "INSERT INTO team_spaces (share_id, name, creds, op_hash, state) \
                 VALUES (?1, 'main', 'none', ?2, 'active')",
                params![&SPACE.0[..], &[0u8; 32][..]],
            )?;
            c.execute(
                "INSERT INTO team_seen (device_id, counter, ts, heads, sig, received_at) \
                 VALUES (?1, 1, ?2, x'00', x'00', ?2)",
                params![BORIS, NOW - 3 * DAY],
            )?;
            Ok(())
        })
        .unwrap();
    let space = domain::open(&paths, &TEAM, &SPACE, DomainKind::Share).unwrap();
    add_space_member(&space, PAVEL, [4u8; 8], "Pavel");
    for n in ["db1", "web1"] {
        space
            .create_host(&NewHost::launcher(n, format!("{n}.example")))
            .unwrap();
    }
    space
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_held (op_hash, device_id, seq, missing, bytes, received_at) \
                 VALUES (?1, ?2, 1, ?1, 10, ?3)",
                params![&[7u8; 32][..], PAVEL, NOW],
            )?;
            Ok(())
        })
        .unwrap();
    paths
}

/// A member row in a space database: the grant that makes the space visible.
fn add_space_member(space: &LauncherStore, device: &str, member: [u8; 8], name: &str) {
    space
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_members (device_id, member_id, name, role, from_seq, \
                 chain_len, state, added_op, grant_op) \
                 VALUES (?1, ?2, ?3, 'writer', 1, 1, 'active', ?4, ?4)",
                params![device, &member[..], name, &[0u8; 32][..]],
            )?;
            Ok(())
        })
        .unwrap();
}

/// What the sync client leaves in `last_round.json` after a round.
fn last_round(
    paths: &ProfilePaths,
    ok: bool,
    reachable: bool,
    update_needed: Option<u16>,
    unreachable_since: Option<i64>,
    rollback: Option<&[&str]>,
) {
    let json = serde_json::json!({
        "at": NOW - 10,
        "ok": ok,
        "hub_reachable": reachable,
        "update_needed": update_needed,
        "unreachable_since": unreachable_since,
        "rollback": rollback,
        "goodbye": null,
    });
    std::fs::write(
        domain::team_dir(paths, &TEAM).join("last_round.json"),
        serde_json::to_vec(&json).unwrap(),
    )
    .unwrap();
}

fn status_of(paths: &ProfilePaths, device: &str) -> (TeamStatus, String) {
    let inputs = client::status_inputs_for(paths, &TEAM, &device.to_string()).unwrap();
    collect_for(paths, &TEAM, &device.to_string(), NOW, inputs).unwrap()
}

#[test]
fn status_json_schema() {
    let st = TeamStatus {
        verdict: Verdict::UpToDate,
        since: None,
        team: Some(TeamStatusTeam {
            id: "0101010101010101".into(),
            name: "Acme".into(),
            role: "admin".into(),
            k: 2,
            k_eff: Some(2),
            spaces: vec![SpaceStatus {
                id: "0303030303030303".into(),
                name: "main".into(),
                hosts: 3,
                synced: Some(NOW),
                held: 1,
            }],
            devices: vec![DeviceStatus {
                id: BORIS.into(),
                name: "laptop".into(),
                member: "Boris".into(),
                recovery: false,
            }],
            last_admin_report: Some(NOW - 3 * DAY),
            admin_lines: vec!["Admin changes need 2 admins to agree".into()],
            notices: Vec::new(),
            receipts: vec![ReceiptStatus {
                removal: "ab".repeat(32),
                reported: 2,
                total: 3,
                missing: vec![MissingDevice {
                    device: PAVEL.into(),
                    name: "phone".into(),
                    age: 3 * DAY,
                }],
            }],
            rollback: Some(RollbackNotice {
                domains: vec!["0202020202020202".into()],
            }),
        }),
    };
    // Key order is the struct order: the committed sample is the contract.
    let sample = include_str!("../status_sample.json");
    assert_eq!(
        serde_json::to_string_pretty(&st).unwrap(),
        sample.trim_end()
    );

    // The compact one-line form `--json` prints, for the states with nulls.
    let removed = TeamStatus {
        verdict: Verdict::Removed,
        since: Some(NOW - DAY),
        team: None,
    };
    assert_eq!(
        serde_json::to_string(&removed).unwrap(),
        format!(
            r#"{{"verdict":"removed","since":{},"team":null}}"#,
            NOW - DAY
        )
    );
    for (v, s) in [
        (Verdict::UpToDate, "up_to_date"),
        (Verdict::HubUnreachable, "hub_unreachable"),
        (Verdict::UpdateNeeded, "update_needed"),
    ] {
        assert_eq!(serde_json::to_string(&v).unwrap(), format!("\"{s}\""));
    }
}

#[test]
fn status_collect_four_states() {
    // Up to date, with the details of a writer.
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    last_round(&paths, true, true, None, None, None);
    let (st, line) = status_of(&paths, PAVEL);
    assert_eq!(line, "Up to date");
    assert_eq!(st.verdict, Verdict::UpToDate);
    assert_eq!(st.since, None);
    let t = st.team.expect("a member sees the team");
    assert_eq!(
        (t.id.as_str(), t.name.as_str(), t.role.as_str()),
        ("0101010101010101", "Acme", "writer")
    );
    assert_eq!(t.k, 2);
    assert_eq!(t.spaces.len(), 1);
    let space = &t.spaces[0];
    assert_eq!(
        (space.name.as_str(), space.hosts, space.held),
        ("main", 2, 1)
    );
    assert_eq!(space.synced, Some(NOW - 10));
    assert_eq!(t.devices.len(), 3);
    assert_eq!(t.last_admin_report, Some(NOW - 3 * DAY));
    assert_eq!(t.rollback, None);

    // Hub unreachable: the run's start, not the last attempt.
    last_round(&paths, false, false, None, Some(NOW - 3600), None);
    let (st, line) = status_of(&paths, PAVEL);
    assert_eq!(st.verdict, Verdict::HubUnreachable);
    assert_eq!(st.since, Some(NOW - 3600));
    assert_eq!(
        line,
        format!(
            "Hub unreachable since {}: nothing to do, you can keep working",
            fmt_time(NOW - 3600)
        )
    );
    assert_eq!(
        st.team.unwrap().spaces[0].synced,
        None,
        "a failed round synced nothing"
    );

    // Update needed.
    last_round(&paths, true, true, Some(9), None, None);
    let (st, line) = status_of(&paths, PAVEL);
    assert_eq!(st.verdict, Verdict::UpdateNeeded);
    // format 9 is newer than this build speaks: no release is invented
    assert!(
        line.starts_with("Update needed: a newer sshub that speaks team format 9: "),
        "{line}"
    );
    assert!(!line.ends_with(": "), "{line}");

    // The Hub went back in time: one notice, the verdict stays.
    last_round(&paths, true, true, None, None, Some(&["0202020202020202"]));
    let (st, line) = status_of(&paths, PAVEL);
    assert_eq!(line, "Up to date");
    assert_eq!(
        st.team.unwrap().rollback,
        Some(RollbackNotice {
            domains: vec!["0202020202020202".into()]
        })
    );

    // Removed: Boris removed Pavel's device a day ago.
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), true);
    last_round(&paths, true, true, None, None, None);
    let (st, line) = status_of(&paths, PAVEL);
    assert_eq!(st.verdict, Verdict::Removed);
    assert_eq!(st.since, Some(NOW - DAY));
    let date = fmt_time(NOW - DAY);
    let date = date.split(' ').next().unwrap();
    assert_eq!(
        line,
        format!("You were removed from Acme by Boris laptop on {date}: run sshub team forget Acme")
    );
}

#[test]
fn status_non_admin_has_empty_admin_lines() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    last_round(&paths, true, true, None, None, None);

    let (st, _) = status_of(&paths, PAVEL);
    let t = st.team.unwrap();
    assert_eq!(t.k_eff, None);
    assert!(t.admin_lines.is_empty());
    assert!(t.receipts.is_empty());
    let json = serde_json::to_value(&t).unwrap();
    assert!(json["k_eff"].is_null());
    assert_eq!(json["admin_lines"], serde_json::json!([]));
    assert_eq!(json["receipts"], serde_json::json!([]));
    // The member list is by name.
    let pavel = t.devices.iter().find(|d| d.id == PAVEL).unwrap();
    assert_eq!(pavel.member, "Pavel");

    // The admin of the same team sees what the member does not.
    let (st, _) = status_of(&paths, BORIS);
    let t = st.team.unwrap();
    assert_eq!(t.role, "admin");
    assert_eq!(t.k_eff, Some(2));
    assert_eq!(
        t.admin_lines,
        vec!["Admin changes need 2 admins to agree".to_string()]
    );
    // Nobody has been removed: nothing to report on.
    assert!(t.receipts.is_empty());
    assert!(roster::members(&roster_db(&paths)).unwrap().len() >= 3);
}

#[test]
fn status_removed_has_null_team() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), true);
    last_round(&paths, true, true, None, None, None);
    let (st, _) = status_of(&paths, PAVEL);
    assert!(st.team.is_none());
    let v = serde_json::to_value(&st).unwrap();
    assert_eq!(v["verdict"], "removed");
    assert!(v["team"].is_null());
    assert_eq!(v["since"], NOW - DAY);
    // The others still see the team.
    let (st, _) = status_of(&paths, MARIA);
    assert!(st.team.is_some());
}

#[test]
fn status_lists_only_spaces_the_member_holds() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    last_round(&paths, true, true, None, None, None);
    // A second space "ops": Pavel is invited into it, not into "main".
    let ops = DomainId([6; 8]);
    domain::open(&paths, &TEAM, &TEAM, DomainKind::Roster)
        .unwrap()
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_spaces (share_id, name, creds, op_hash, state) \
                 VALUES (?1, 'ops', 'none', ?2, 'active')",
                params![&ops.0[..], &[0u8; 32][..]],
            )?;
            Ok(())
        })
        .unwrap();
    let ops_db = domain::open(&paths, &TEAM, &ops, DomainKind::Share).unwrap();
    add_space_member(&ops_db, PAVEL, [4u8; 8], "Pavel");
    // Pavel holds no grant in "main" any more.
    domain::open(&paths, &TEAM, &SPACE, DomainKind::Share)
        .unwrap()
        .with_conn(|c| {
            c.execute("DELETE FROM team_members", [])?;
            Ok(())
        })
        .unwrap();
    let names = |device: &str| -> Vec<String> {
        status_of(&paths, device)
            .0
            .team
            .unwrap()
            .spaces
            .into_iter()
            .map(|s| s.name)
            .collect()
    };
    // the writer sees only the space he holds
    assert_eq!(names(PAVEL), ["ops"]);
    // an admin sees every space of the member list
    assert_eq!(names(BORIS), ["main", "ops"]);
}

#[test]
fn removed_line_names_who_removed_from_the_goodbye_stub() {
    use crate::team::status::stub_facts;
    let stub = "sshub-goodbye v1 device=cccccccccccccccc by=aaaaaaaaaaaaaaaa at=1799900000 team=\"Acme\" admin=\"Maria Ivanova\"\nlink=00\n";
    assert_eq!(
        stub_facts(stub),
        Some(("Maria Ivanova".to_string(), 1_799_900_000))
    );
    assert_eq!(stub_facts("nonsense"), None);
    // a removed device that never received the cut op still names the admin
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    let inputs = client::TeamStatusInputs {
        verdict: Verdict::Removed,
        since: None,
        rollback: None,
        goodbye: Some(stub.to_string()),
    };
    let (st, line) =
        collect_for(&paths, &TEAM, &"dddddddddddddddd".to_string(), NOW, inputs).unwrap();
    assert_eq!(st.verdict, Verdict::Removed);
    assert!(st.team.is_none());
    assert!(
        line.starts_with("You were removed from Acme by Maria Ivanova on "),
        "{line}"
    );
    assert!(line.ends_with("run sshub team forget Acme"), "{line}");
}

#[test]
fn a_join_that_never_finished_is_reported_not_crashed() {
    use crate::cli::team_cmd::ctx::Ctx;
    let dir = tempfile::tempdir().unwrap();
    let paths = profile(dir.path());
    // the member list file exists (the join created it) but holds no team yet
    domain::open(&paths, &TEAM, &TEAM, DomainKind::Roster).unwrap();
    let ctx = Ctx::new(paths);
    // every verb that lists teams still works; the team is named by its id
    assert_eq!(ctx.teams().unwrap(), vec![(TEAM, TEAM.hex())]);
    assert!(!ctx.joined(&ctx.roster(&TEAM).unwrap()));
    // `team status` refuses in plain words and names the way out
    let (code, text) =
        crate::cli::team_cmd::error_text("status", &ctx.not_joined(&TEAM, "show the team status"));
    assert_eq!(code, 1);
    assert_eq!(
        text,
        "Can't show the team status: this team was not joined completely. Run sshub team forget 0101010101010101 and join again with a new invite."
    );
    assert!(!text.contains("policy has no"));
    assert!(crate::team::words::is_clean(&text).is_ok(), "{text}");
    // a finished team is unaffected
    let dir2 = tempfile::tempdir().unwrap();
    let done = Ctx::new(fixture(dir2.path(), false));
    assert!(done.joined(&done.roster(&TEAM).unwrap()));
}

#[test]
fn a_fresh_joiner_sees_the_spaces_of_his_invite_before_the_first_sync() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    // the joiner has the member list and no space database yet; the invite names "main"
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(
            domain::team_dir(&paths, &TEAM).join(format!("share-{}.db{suffix}", SPACE.hex())),
        );
    }
    let roster = roster_db(&paths);
    roster
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_invites (invite_id, approver, role, spaces, for_member, expiry, \
                 ssh_pub, label, creator, op_hash, state, used_by) \
                 VALUES (x'0a0a0a0a0a0a0a0a', 'any', 'writer', ?1, NULL, 1, x'00', 'pavel', ?2, \
                 x'00', 'used', ?3)",
                params![SPACE.hex(), BORIS, &[0u8; 32][..]],
            )?;
            Ok(())
        })
        .unwrap();
    let seen = crate::team::view::visible_spaces(&paths, &TEAM, &roster, PAVEL).unwrap();
    assert_eq!(
        seen.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["main"]
    );
    // a member who was not named by an invite and holds no database sees nothing
    let none =
        crate::team::view::visible_spaces(&paths, &TEAM, &roster, "eeeeeeeeeeeeeeee").unwrap();
    assert!(none.is_empty());
}

#[test]
fn forget_removes_only_the_teams_own_store_entry() {
    use crate::credentials::{FilePasswordStore, PasswordStore};
    let dir = tempfile::tempdir().unwrap();
    let paths = profile(dir.path());
    let file = dir.path().join("credentials.json");
    let store = FilePasswordStore::new(file.clone());
    store.set("host:1", "personal-secret").unwrap();
    // a team joined and its device key stored under its own entry
    domain::identity(&paths, &store, &TEAM).unwrap();
    let both: std::collections::HashMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert!(
        both.contains_key(&format!("team-key:{}", TEAM.hex())),
        "{both:?}"
    );
    domain::forget(&paths, &store, &TEAM).unwrap();
    let left: std::collections::HashMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    // exactly the personal entry is left, unchanged; the team directory is gone
    assert_eq!(
        left,
        std::collections::HashMap::from([("host:1".to_string(), "personal-secret".to_string())])
    );
    assert!(!domain::team_dir(&paths, &TEAM).exists());
}

#[test]
fn update_line_and_ago_texts() {
    use crate::team::status::update_line;
    use crate::team::words::ago;
    // a format this build does not speak: no version is guessed; one it speaks: this build's
    assert_eq!(
        update_line(2, "0.21.1", 1, Some("npm")),
        "Update needed: a newer sshub that speaks team format 2: npm install -g sshub"
    );
    assert_eq!(
        update_line(1, "0.21.1", 1, Some("cargo")),
        "Update needed: sshub 0.21: cargo install sshub"
    );
    assert_eq!(
        update_line(3, "1.4.0", 1, None),
        "Update needed: a newer sshub that speaks team format 3: update sshub the way you installed it"
    );
    // one time word: never "just now ago"
    assert_eq!(ago(10), "just now");
    assert_eq!(ago(300), "5 minutes ago");
    assert_eq!(ago(86_400), "1 day ago");
}

/// Store an op of the roster log the way a round would (parsed back by `from_canonical`).
fn put_op(
    paths: &ProfilePaths,
    device: &str,
    seq: u64,
    at: i64,
    body: sshub_sync_proto::team::TeamOp,
) -> [u8; 32] {
    use sshub_sync_proto::oplog::{Op, OpBody};
    let op = Op {
        device_id: device.to_string(),
        seq,
        lamport: seq,
        prev_hash: [0; 32],
        timestamp: at,
        epoch: 0,
        domain: Some(TEAM.0),
        alg: sshub_sync_proto::crypto::ALG_CURRENT,
        body: OpBody::Team(body),
        signature: [9; 64],
    };
    let hash = op.hash();
    let kind = match &op.body {
        OpBody::Team(t) => t.kind().to_string(),
        _ => unreachable!(),
    };
    roster_db(paths)
        .with_conn(|c| {
            c.execute(
                "INSERT INTO sync_ops (op_hash, device_id, seq, lamport, prev_hash, epoch, canonical, \
                 signature, kind, timestamp, state, reason, received_at) \
                 VALUES (?1, ?2, ?3, ?3, ?4, 0, ?5, ?6, ?7, ?8, 'applied', NULL, ?8)",
                params![
                    &hash[..],
                    device,
                    seq as i64,
                    &[0u8; 32][..],
                    op.canonical_bytes(),
                    &op.signature[..],
                    kind,
                    at
                ],
            )?;
            Ok(())
        })
        .unwrap();
    hash
}

/// Boris's device is the recovery device that signs the cuts of these tests.
fn make_boris_a_recovery_device(paths: &ProfilePaths) {
    roster_db(paths)
        .with_conn(|c| {
            c.execute(
                "UPDATE team_members SET is_recovery = 1 WHERE device_id = ?1",
                params![BORIS],
            )?;
            Ok(())
        })
        .unwrap();
}

fn recovery_cut(device: &str) -> sshub_sync_proto::team::TeamOp {
    use sshub_sync_proto::team::{Cut, GrantRef, TeamOp};
    let g = GrantRef {
        op: [1; 32],
        device: MARIA.to_string(),
    };
    TeamOp::MemberRemove {
        member: DomainId([1; 8]),
        cuts: vec![Cut {
            device: device.to_string(),
            last_seq: 1,
            last_hash: [2; 32],
            target_basis: None,
            target_role_basis: g.clone(),
            last_seen_counter: 0,
            void_recovery: true,
        }],
        basis: g,
    }
}

#[test]
fn status_tells_a_device_about_a_recovery_cut_until_it_is_rejected() {
    use sshub_sync_proto::team::TeamOp;
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    make_boris_a_recovery_device(&paths);
    last_round(&paths, true, true, None, None, None);
    // nothing yet
    let (st, _) = status_of(&paths, PAVEL);
    assert!(st.team.unwrap().notices.is_empty());
    // a recovery-signed cut names Pavel's device (Boris's device is a recovery device here)
    let cut = put_op(&paths, BORIS, 5, NOW - DAY, recovery_cut(PAVEL));
    let t = status_of(&paths, PAVEL).0.team.unwrap();
    assert_eq!(t.notices.len(), 1, "{:?}", t.notices);
    assert_eq!(
        t.notices[0],
        format!(
            "This device was cut by a recovery on {}. If you did not do this, run sshub team recovery reject.",
            crate::team::status::date_of(NOW - DAY)
        )
    );
    // a cut signed by an ordinary admin device is not a recovery cut
    let dir_b = tempfile::tempdir().unwrap();
    let plain = fixture(dir_b.path(), false);
    put_op(&plain, BORIS, 5, NOW - DAY, recovery_cut(PAVEL));
    assert!(status_of(&plain, PAVEL).0.team.unwrap().notices.is_empty());
    // a reject answers it
    put_op(
        &paths,
        PAVEL,
        6,
        NOW,
        TeamOp::RecoveryReject { cut_hash: cut },
    );
    assert!(status_of(&paths, PAVEL).0.team.unwrap().notices.is_empty());
}

#[test]
fn status_says_a_held_admin_role_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    last_round(&paths, true, true, None, None, None);
    // Maria is the owner; a device a recovery added for her holds writer level, state held
    let recovered = "dddddddddddddddd";
    roster_db(&paths)
        .with_conn(|c| {
            c.execute(
                "INSERT INTO team_members (device_id, member_id, name, role, from_seq, chain_len, \
                 state, via_recovery, added_op, grant_op) \
                 VALUES (?1, ?2, 'Maria', 'writer', 1, 1, 'held', 1, ?3, ?3)",
                params![recovered, &[1u8; 8][..], &[0u8; 32][..]],
            )?;
            Ok(())
        })
        .unwrap();
    let t = status_of(&paths, recovered).0.team.unwrap();
    // it has no space yet either (a recovery-added device holds none), and says so first
    assert_eq!(
        t.notices,
        [
            "This device is not in any space yet. Ask an admin to run sshub team space add-device dddddddddddddddd.",
            "Your owner role is held until another admin confirms it; that comes with a newer sshub. You can work as a writer meanwhile."
        ]
    );
    // an ordinary writer device says nothing, and neither does a held device of a writer member
    assert!(status_of(&paths, PAVEL).0.team.unwrap().notices.is_empty());
    roster_db(&paths)
        .with_conn(|c| {
            c.execute(
                "UPDATE team_members SET state = 'held' WHERE device_id = ?1",
                params![PAVEL],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(status_of(&paths, PAVEL).0.team.unwrap().notices.is_empty());
}

fn removed_inputs(goodbye: Option<String>) -> client::TeamStatusInputs {
    client::TeamStatusInputs {
        verdict: Verdict::Removed,
        since: None,
        rollback: None,
        goodbye,
    }
}

#[test]
fn a_removed_device_hears_that_a_recovery_cut_it() {
    use sshub_sync_proto::oplog::{Op, OpBody};
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    let text = |at: i64| {
        format!(
            "This device was cut by a recovery on {}. If you did not do this, run sshub team recovery reject.",
            crate::team::status::date_of(at)
        )
    };
    let dev = PAVEL.to_string();
    make_boris_a_recovery_device(&paths);

    // (a) the cutting op is in the roster log (an applied recovery cut)
    put_op(&paths, BORIS, 5, NOW - DAY, recovery_cut(PAVEL));
    let (st, line) = collect_for(&paths, &TEAM, &dev, NOW, removed_inputs(None)).unwrap();
    assert_eq!(st.verdict, Verdict::Removed);
    assert!(st.team.is_none());
    assert_eq!(line, text(NOW - DAY));
    // a rejected cut is an ordinary removal again
    // (the reject names the cut op by its hash)
    let cut_hash = {
        let dir2 = tempfile::tempdir().unwrap();
        let p2 = fixture(dir2.path(), false);
        make_boris_a_recovery_device(&p2);
        put_op(&p2, BORIS, 5, NOW - DAY, recovery_cut(PAVEL))
    };
    put_op(
        &paths,
        PAVEL,
        6,
        NOW,
        sshub_sync_proto::team::TeamOp::RecoveryReject { cut_hash },
    );
    let (_, line) = collect_for(&paths, &TEAM, &dev, NOW, removed_inputs(None)).unwrap();
    assert!(line.starts_with("You were removed from Acme"), "{line}");

    // (b) the device never got the op: the verified goodbye stub carries it as `link=`
    let dir3 = tempfile::tempdir().unwrap();
    let paths3 = fixture(dir3.path(), false);
    // the same cut op signed by an ordinary admin device is a plain removal, whatever its flags
    let plain_cut_stub = {
        let op = sshub_sync_proto::oplog::Op {
            device_id: BORIS.to_string(),
            seq: 5,
            lamport: 5,
            prev_hash: [0; 32],
            timestamp: NOW - 2 * DAY,
            epoch: 0,
            domain: Some(TEAM.0),
            alg: sshub_sync_proto::crypto::ALG_CURRENT,
            body: sshub_sync_proto::oplog::OpBody::Team(recovery_cut(PAVEL)),
            signature: [9; 64],
        };
        let mut link = op.canonical_bytes();
        link.extend_from_slice(&op.signature);
        format!(
            "sshub-goodbye v1 device={PAVEL} by={BORIS} at={} team=\"Acme\" admin=\"Boris\"\nlink={}\n",
            NOW - 2 * DAY,
            hex::encode(&link)
        )
    };
    let (_, line) = collect_for(
        &paths3,
        &TEAM,
        &dev,
        NOW,
        removed_inputs(Some(plain_cut_stub)),
    )
    .unwrap();
    assert!(
        line.starts_with("You were removed from Acme by Boris on "),
        "an admin cut is not a recovery cut: {line}"
    );
    make_boris_a_recovery_device(&paths3);
    let op = Op {
        device_id: BORIS.to_string(),
        seq: 5,
        lamport: 5,
        prev_hash: [0; 32],
        timestamp: NOW - 2 * DAY,
        epoch: 0,
        domain: Some(TEAM.0),
        alg: sshub_sync_proto::crypto::ALG_CURRENT,
        body: OpBody::Team(recovery_cut(PAVEL)),
        signature: [9; 64],
    };
    let mut link = op.canonical_bytes();
    link.extend_from_slice(&op.signature);
    let stub = format!(
        "sshub-goodbye v1 device={PAVEL} by={BORIS} at={} team=\"Acme\" admin=\"Boris\"\nlink={}\n",
        NOW - 2 * DAY,
        hex::encode(&link)
    );
    let (st, line) = collect_for(&paths3, &TEAM, &dev, NOW, removed_inputs(Some(stub))).unwrap();
    assert_eq!(st.verdict, Verdict::Removed);
    assert_eq!(line, text(NOW - 2 * DAY));

    // an ordinary (admin) cut keeps the plain text, and names who did it
    let plain = format!(
        "sshub-goodbye v1 device={PAVEL} by={BORIS} at={} team=\"Acme\" admin=\"Boris\"\nlink=00\n",
        NOW - DAY
    );
    let (_, line) = collect_for(&paths3, &TEAM, &dev, NOW, removed_inputs(Some(plain))).unwrap();
    assert!(
        line.starts_with("You were removed from Acme by Boris on "),
        "{line}"
    );
}

#[test]
fn a_member_device_in_no_space_is_told_how_to_get_one() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    last_round(&paths, true, true, None, None, None);
    // Pavel is in "main": nothing to say. Take his grant away and he is in no space.
    assert!(status_of(&paths, PAVEL).0.team.unwrap().notices.is_empty());
    domain::open(&paths, &TEAM, &SPACE, DomainKind::Share)
        .unwrap()
        .with_conn(|c| {
            c.execute(
                "DELETE FROM team_members WHERE device_id = ?1",
                params![PAVEL],
            )?;
            Ok(())
        })
        .unwrap();
    let notes = status_of(&paths, PAVEL).0.team.unwrap().notices;
    assert_eq!(
        notes,
        [format!(
            "This device is not in any space yet. Ask an admin to run sshub team space add-device {PAVEL}."
        )]
    );
    assert!(crate::team::words::is_clean(&notes[0]).is_ok(), "{notes:?}");
    // an admin sees every space and is never told this
    assert!(status_of(&paths, BORIS).0.team.unwrap().notices.is_empty());
}

#[test]
fn status_says_a_recovery_phrase_is_not_on_the_hub_until_a_round_pushes_it() {
    use crate::team::status::{recovery_pending_text, set_recovery_pending};
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(dir.path(), false);
    // the last good round was at NOW - 10 (see last_round)
    last_round(&paths, true, true, None, None, None);
    let text = recovery_pending_text(&TEAM);
    assert_eq!(
        text,
        "Your recovery phrase is saved on this computer but has not reached the Hub yet, so it cannot be used to recover until it does. It goes out with your next sync: sshub team sync-now --team 0101010101010101."
            .replace("sshub team sync-now", "sshub sync-now")
    );
    assert!(crate::team::words::is_clean(&text).is_ok(), "{text}");
    // nothing recorded: nothing said
    let notes = |paths: &ProfilePaths| status_of(paths, PAVEL).0.team.unwrap().notices;
    assert!(notes(&paths).is_empty());
    // saved after the last good round: said, until a good round runs after it
    set_recovery_pending(&paths, &TEAM, Some(NOW)).unwrap();
    assert_eq!(notes(&paths), std::slice::from_ref(&text));
    // a round that completed well AFTER the registration has pushed it
    set_recovery_pending(&paths, &TEAM, Some(NOW - 100)).unwrap();
    assert!(notes(&paths).is_empty());
    // a failed round after it does not
    set_recovery_pending(&paths, &TEAM, Some(NOW - 100)).unwrap();
    last_round(&paths, false, true, None, None, None);
    assert_eq!(notes(&paths), [text]);
    // cleared
    set_recovery_pending(&paths, &TEAM, None).unwrap();
    assert!(notes(&paths).is_empty());
}
