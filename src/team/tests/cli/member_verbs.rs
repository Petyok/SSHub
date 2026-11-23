//! Pure parts of the member, policy, space and Hub verbs: refusal texts, the
//! stale-view gate, the removal screen and the JSON shapes. No Hub, no
//! keyring, no network.

use serde_json::json;
use sshub_sync_proto::team::{DomainId, Preset, Role};

use crate::cli::team_cmd::args::parse;
use crate::cli::team_cmd::members::{self, RemoveFacts, RemoveRefusal, TransferMode};
use crate::cli::team_cmd::{hubcmd, policy, space};
use crate::team::roster::{MemberRow, MemberState};
use crate::team::words::is_clean;

const NOW: i64 = 1_800_000_000;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn clean(text: &str) {
    assert_eq!(is_clean(text), Ok(()), "{text}");
}

fn row(
    member: u8,
    member_name: &str,
    device: &str,
    name: &str,
    role: Role,
    state: MemberState,
) -> MemberRow {
    MemberRow {
        member: DomainId([member; 8]),
        member_name: member_name.into(),
        device: device.into(),
        name: name.into(),
        role,
        state,
        is_recovery: false,
        chain_len: 1,
    }
}

fn facts(signer: Option<Role>, target: Role) -> RemoveFacts {
    RemoveFacts {
        signer_role: signer,
        signer_is_target: false,
        signer_chain: 2,
        target_role: target,
        target_chain: 2,
        active_owners: 1,
        k_eff: 1,
    }
}

// ---------------------------------------------------------------- remove

#[test]
fn remove_requires_typed_confirmation_when_view_stale() {
    let stale = "Can't remove Maria: your view of the team is 6 minutes old and members added since may be missing. Run sshub sync-now first, or repeat with --confirm-stale. Nothing was changed.";
    let never = "Can't remove Maria: your view of the team has never been refreshed and members added since may be missing. Run sshub sync-now first, or repeat with --confirm-stale. Nothing was changed.";
    let typed = "Can't remove Maria: this needs a typed confirmation. Run it in a terminal or repeat with --yes. Nothing was changed.";
    let gate =
        |last, confirm, yes, tty| members::remove_gate("Maria", last, NOW, confirm, yes, tty);
    let old = Some(NOW - 360);

    // stale: refused with the stale text, with or without a terminal or --yes
    assert_eq!(gate(old, false, false, true).as_deref(), Some(stale));
    assert_eq!(gate(old, false, true, true).as_deref(), Some(stale));
    assert_eq!(gate(old, false, true, false).as_deref(), Some(stale));
    // no round at all reads "never been refreshed"
    assert_eq!(gate(None, false, true, true).as_deref(), Some(never));
    // --confirm-stale clears only the stale check
    assert_eq!(gate(old, true, false, false).as_deref(), Some(typed));
    assert_eq!(gate(old, true, false, true), None);
    assert_eq!(gate(old, true, true, false), None);
    // fresh: neither flag is needed with a terminal; without one only --yes helps
    let fresh = Some(NOW - 299);
    assert_eq!(gate(fresh, false, false, true), None);
    assert_eq!(gate(fresh, false, false, false).as_deref(), Some(typed));
    assert_eq!(gate(fresh, false, true, false), None);
    clean(stale);
    clean(never);
    clean(typed);

    // the flags reach the verb as switches, --device as a value
    let p = parse(
        &args(&[
            "Maria",
            "--yes",
            "--confirm-stale",
            "--device",
            "0123456789abcdef",
        ]),
        &members::REMOVE_SPEC,
    )
    .unwrap();
    assert!(p.switch("yes") && p.switch("confirm-stale"));
    assert_eq!(p.value("device"), Some("0123456789abcdef"));
    assert_eq!(p.pos, vec!["Maria".to_string()]);
}

#[test]
fn view_staleness_boundary_300_seconds() {
    assert_eq!(members::view_is_stale(Some(NOW), NOW), None);
    assert_eq!(members::view_is_stale(Some(NOW - 299), NOW), None);
    assert_eq!(members::view_is_stale(Some(NOW - 300), NOW), None);
    assert_eq!(members::view_is_stale(Some(NOW - 301), NOW), Some(5));
    assert_eq!(members::view_is_stale(Some(NOW - 359), NOW), Some(5));
    assert_eq!(members::view_is_stale(Some(NOW - 360), NOW), Some(6));
    assert_eq!(members::view_is_stale(Some(NOW - 7200), NOW), Some(120));
    // a round stamped in the future (clock skew) is not stale
    assert_eq!(members::view_is_stale(Some(NOW + 50), NOW), None);
    assert_eq!(members::view_is_stale(None, NOW), Some(members::NEVER));
}

#[test]
fn remove_refusal_reasons_text() {
    // 1: not an admin
    let f = facts(Some(Role::Writer), Role::Reader);
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::NotAdmin));
    let t = members::remove_refusal_text("Maria", &RemoveRefusal::NotAdmin);
    assert_eq!(
        t,
        "Can't remove Maria: you are not an admin. Ask an admin. sshub team remove Maria."
    );
    // a removed device has no role at all
    assert_eq!(
        members::remove_refusal(&facts(None, Role::Reader)),
        Some(RemoveRefusal::NotAdmin)
    );
    // a member may cut his own device without being an admin
    let mut own = facts(Some(Role::Writer), Role::Writer);
    own.signer_is_target = true;
    assert_eq!(members::remove_refusal(&own), None);

    // 2: the target is the owner
    let f = facts(Some(Role::Admin), Role::Owner);
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::IsOwner));
    let t = members::remove_refusal_text("Maria", &RemoveRefusal::IsOwner);
    assert!(
        t.starts_with("Can't remove Maria: Maria is the owner. "),
        "{t}"
    );

    // 3: the last owner removes himself
    let mut f = facts(Some(Role::Owner), Role::Owner);
    f.signer_is_target = true;
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::LastOwner));
    let t = members::remove_refusal_text("Maria", &RemoveRefusal::LastOwner);
    assert!(
        t.starts_with(
            "Can't remove Maria: you cannot remove the last owner; transfer ownership first. "
        ),
        "{t}"
    );
    f.active_owners = 2;
    assert_eq!(members::remove_refusal(&f), None);

    // 4: an admin target, a junior signer, a team that needs cosigns
    let mut f = facts(Some(Role::Admin), Role::Admin);
    f.k_eff = 2;
    f.signer_chain = 5;
    f.target_chain = 2;
    assert_eq!(
        members::remove_refusal(&f),
        Some(RemoveRefusal::AdminNeedsSenior)
    );
    let t = members::remove_refusal_text("Maria", &RemoveRefusal::AdminNeedsSenior);
    assert!(
        t.starts_with("Can't remove Maria: Maria is an admin, and removing an admin needs the owner or a more senior admin. "),
        "{t}"
    );
    // 5: equal rank at k_eff 2 needs the cosign this sshub cannot collect
    f.signer_chain = 2;
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::Cosign));
    assert_eq!(
        members::remove_refusal_text("Maria", &RemoveRefusal::Cosign),
        "Can't remove an admin: this team needs a second admin's signature for it and this sshub cannot collect it yet. It needs a newer sshub. Nothing was changed."
    );
    // the owner and a strictly senior admin remove an admin alone at any k_eff
    f.signer_role = Some(Role::Owner);
    f.k_eff = 3;
    assert_eq!(members::remove_refusal(&f), None);
    f.signer_role = Some(Role::Admin);
    f.signer_chain = 1;
    assert_eq!(members::remove_refusal(&f), None);
    // at k_eff 1 a junior or equal admin is still refused by seniority, never by a raw code
    f.signer_chain = 5;
    f.k_eff = 1;
    assert_eq!(
        members::remove_refusal(&f),
        Some(RemoveRefusal::AdminNeedsSenior)
    );
    f.signer_chain = 2;
    assert_eq!(
        members::remove_refusal(&f),
        Some(RemoveRefusal::AdminNeedsSenior)
    );
    // the owner removes an admin alone at k_eff 1
    f.signer_role = Some(Role::Owner);
    assert_eq!(members::remove_refusal(&f), None);
    // an admin removes a writer without a cosign
    let mut w = facts(Some(Role::Admin), Role::Writer);
    w.k_eff = 3;
    assert_eq!(members::remove_refusal(&w), None);

    // --device of someone else's device
    let t = members::not_a_device_text("Maria", "0123456789abcdef");
    assert_eq!(
        t,
        "Can't remove 0123456789abcdef: it is not a device of Maria. Pick one from sshub team members. sshub team remove Maria --device <id>."
    );
    for r in [
        RemoveRefusal::NotAdmin,
        RemoveRefusal::IsOwner,
        RemoveRefusal::LastOwner,
        RemoveRefusal::AdminNeedsSenior,
        RemoveRefusal::Cosign,
    ] {
        clean(&members::remove_refusal_text("Maria", &r));
    }
    clean(&t);
}

#[test]
fn removal_screen_three_lines() {
    let s = members::removal_screen("Maria", 2, &[]);
    let lines: Vec<&str> = s.lines().collect();
    assert_eq!(lines.len(), 3, "{s}");
    assert!(lines[0].contains("Passwords saved before: nothing is stored for team spaces yet"));
    assert!(lines[0].contains("none, spaces hold hosts only"));
    assert_eq!(lines[1], "Future passwords: nothing to seal");
    assert_eq!(lines[2], "Locking out: 2 devices of Maria stop syncing");

    let cascade = vec![
        ("Ivan".to_string(), "Maria".to_string()),
        ("Olga".to_string(), "Maria".to_string()),
    ];
    let s = members::removal_screen("Maria", 1, &cascade);
    assert_eq!(s.lines().count(), 3);
    assert_eq!(
        s.lines().last(),
        Some("Locking out: 1 device of Maria stops syncing; also removes 2 members he added: Ivan, Olga")
    );
    clean(&s);
}

// ------------------------------------------------------- members / list

#[test]
fn members_json_shape_sorted_and_excludes_relay() {
    let rows = vec![
        row(
            2,
            "Zed",
            "bbbbbbbbbbbbbbbb",
            "phone",
            Role::Writer,
            MemberState::Active,
        ),
        row(
            9,
            "hub",
            "cccccccccccccccc",
            "relay",
            Role::Relay,
            MemberState::Active,
        ),
        row(
            1,
            "Maria",
            "aaaaaaaaaaaaaaaa",
            "laptop",
            Role::Owner,
            MemberState::Active,
        ),
        row(
            1,
            "Maria",
            "dddddddddddddddd",
            "desktop",
            Role::Owner,
            MemberState::Held,
        ),
    ];
    let out = members::member_rows(&rows, false);
    assert_eq!(
        serde_json::to_value(&out).unwrap(),
        json!([
            {"member":"0101010101010101","member_name":"Maria","device":"dddddddddddddddd","device_name":"desktop","role":"owner","state":"held","recovery":false,"chain_len":1},
            {"member":"0101010101010101","member_name":"Maria","device":"aaaaaaaaaaaaaaaa","device_name":"laptop","role":"owner","state":"active","recovery":false,"chain_len":1},
            {"member":"0202020202020202","member_name":"Zed","device":"bbbbbbbbbbbbbbbb","device_name":"phone","role":"writer","state":"active","recovery":false,"chain_len":1}
        ])
    );
    let text = members::members_text(&out);
    assert!(text.contains("Maria  desktop  owner  waiting for an earlier change"));
    clean(&text);
}

#[test]
fn members_all_includes_cut_state() {
    let rows = vec![
        row(
            1,
            "Maria",
            "aaaaaaaaaaaaaaaa",
            "laptop",
            Role::Owner,
            MemberState::Active,
        ),
        row(
            3,
            "Ivan",
            "eeeeeeeeeeeeeeee",
            "old",
            Role::Writer,
            MemberState::Cut,
        ),
    ];
    let default = members::member_rows(&rows, false);
    assert_eq!(default.len(), 1);
    assert_eq!(default[0].member_name, "Maria");
    let all = members::member_rows(&rows, true);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].member_name, "Ivan");
    assert_eq!(all[0].state, "cut");
    // a person reads "removed", never the internal word
    let text = members::members_text(&all);
    assert!(text.contains("Ivan  old  writer  removed"), "{text}");
    clean(&text);
}

#[test]
fn list_json_shape() {
    let rows = vec![members::TeamListRow {
        team: "0101010101010101".into(),
        name: "Acme".into(),
        role: "owner".into(),
        spaces: vec![
            members::SpaceJson {
                space: "0202020202020202".into(),
                name: "main".into(),
            },
            members::SpaceJson {
                space: "0303030303030303".into(),
                name: "ops".into(),
            },
        ],
        hub: "hub.example:22".into(),
    }];
    assert_eq!(
        serde_json::to_value(&rows).unwrap(),
        json!([{"team":"0101010101010101","name":"Acme","role":"owner","spaces":[{"space":"0202020202020202","name":"main"},{"space":"0303030303030303","name":"ops"}],"hub":"hub.example:22"}])
    );
    let text = members::list_text(&rows);
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains("Acme (owner)") && text.contains("main, ops"));
    clean(&text);
}

// -------------------------------------------------------- owner-transfer

#[test]
fn owner_transfer_json_shape() {
    let hash = [0x5au8; 32];
    let v = members::op_json(&hash);
    assert_eq!(v, json!({ "op": "5a".repeat(32) }));
    assert_eq!(v["op"].as_str().unwrap().len(), 64);

    // the refusals before any op is built
    let direct = members::transfer_refusal(TransferMode::Direct, Some(Role::Admin), 2).unwrap();
    assert!(direct.starts_with(
        "Can't transfer ownership: only the owner can hand over ownership directly. "
    ));
    assert_eq!(
        members::transfer_refusal(TransferMode::Direct, Some(Role::Owner), 0),
        None
    );
    assert!(members::transfer_refusal(TransferMode::Propose, Some(Role::Writer), 2).is_some());
    assert!(members::transfer_refusal(TransferMode::Propose, Some(Role::Admin), 1).is_some());
    assert_eq!(
        members::transfer_refusal(TransferMode::Propose, Some(Role::Admin), 2),
        None
    );
    assert_eq!(
        members::transfer_refusal(TransferMode::Confirm, Some(Role::Admin), 0),
        None
    );
    // a cancel is never refused up front: the authority decides who was an owner device at the
    // proposal (a deposed owner's device may cancel), and its refusal is mapped to words
    for role in [Role::Owner, Role::Admin, Role::Writer, Role::Reader] {
        assert_eq!(
            members::transfer_refusal(TransferMode::Cancel, Some(role), 3),
            None,
            "{role:?}"
        );
    }
    for (m, r) in [
        (TransferMode::Direct, Role::Admin),
        (TransferMode::Propose, Role::Owner),
    ] {
        clean(&members::transfer_refusal(m, Some(r), 0).unwrap());
    }
}

#[test]
fn cosign_text_exact() {
    for action in [
        "add an admin",
        "remove an admin",
        "change an admin's role",
        "transfer ownership",
    ] {
        let t = members::cosign_text(action);
        assert_eq!(
            t,
            format!("Can't {action}: this team needs a second admin's signature for it and this sshub cannot collect it yet. It needs a newer sshub. Nothing was changed.")
        );
        clean(&t);
    }
}

// ---------------------------------------------------------------- policy

#[test]
fn policy_min_format_above_build_refused() {
    let build = crate::team::team_format();
    let n = build + 1;
    assert_eq!(
        policy::min_format_refusal(n),
        Some(format!(
            "Can't raise the minimum version: {n} is newer than this sshub supports ({build}). It needs a newer sshub."
        ))
    );
    assert_eq!(policy::min_format_refusal(build), None);
    assert_eq!(policy::min_format_refusal(0), None);
    clean(&policy::min_format_refusal(u16::MAX).unwrap());
    assert_eq!(
        policy::not_admin_text(
            "check the minimum version",
            "sshub team policy --min-format N --check."
        ),
        "Can't check the minimum version: you are not an admin. Ask an admin. sshub team policy --min-format N --check."
    );

    // the plain form: the owner is a NAME, the preset a lower case word
    let p = policy::PolicyJson {
        name: "Acme".into(),
        preset: policy::preset_name(Preset::Company),
        k: 2,
        k_eff: 1,
        min_format: 1,
        owner: "Maria".into(),
    };
    assert_eq!(
        serde_json::to_value(&p).unwrap(),
        json!({"name":"Acme","preset":"company","k":2,"k_eff":1,"min_format":1,"owner":"Maria"})
    );
    let text = policy::policy_text(&p);
    assert!(text.contains("Owner: Maria") && text.contains("(now 1)"));
    clean(&text);
}

#[test]
fn policy_check_json_shape() {
    let formats = vec![
        ("2222222222222222".to_string(), 1u16),
        ("1111111111111111".to_string(), 1),
        ("3333333333333333".to_string(), 2),
        ("4444444444444444".to_string(), 3),
    ];
    let behind = policy::behind(2, &formats, |d| format!("dev-{}", &d[..2]));
    let out = policy::CheckJson {
        min_format: 2,
        behind,
    };
    assert_eq!(
        serde_json::to_value(&out).unwrap(),
        json!({"min_format":2,"behind":[
            {"device":"1111111111111111","name":"dev-11","format":1},
            {"device":"2222222222222222","name":"dev-22","format":1}
        ]})
    );
    // nothing behind: an empty array, not a missing key
    let none = policy::CheckJson {
        min_format: 1,
        behind: policy::behind(1, &formats, |d| d.to_string()),
    };
    assert_eq!(
        serde_json::to_value(&none).unwrap(),
        json!({"min_format":1,"behind":[]})
    );
}

// ----------------------------------------------------------------- space

#[test]
fn space_create_names_refused() {
    let existing = vec!["main".to_string()];
    let slash = space::space_name_refusal("a/b", &existing, true).unwrap();
    assert_eq!(
        slash,
        "Can't create the space \"a/b\": names cannot contain / or @. Pick another name. sshub team space create <name>."
    );
    let at = space::space_name_refusal("a@b", &existing, true).unwrap();
    assert!(at.starts_with("Can't create the space \"a@b\": names cannot contain / or @. "));
    let dup = space::space_name_refusal("main", &existing, true).unwrap();
    assert!(dup.starts_with("Can't create the space \"main\": a space named main already exists. "));
    let nonadmin = space::space_name_refusal("ops", &existing, false).unwrap();
    assert!(nonadmin.starts_with("Can't create the space \"ops\": only admins can create spaces. "));
    assert_eq!(space::space_name_refusal("ops", &existing, true), None);
    for t in [&slash, &at, &dup, &nonadmin] {
        clean(t);
    }
}

#[test]
fn space_create_passwords_yes_is_notice_not_refusal() {
    let n = space::passwords_notice(true).expect("a yes gets the notice");
    assert_eq!(
        n,
        "Saved passwords for a space need a later sshub; the space is hosts only"
    );
    assert!(!n.starts_with("Can't"));
    assert_eq!(space::passwords_notice(false), None);
    // the name check does not depend on the answer: the space is still made
    assert_eq!(space::space_name_refusal("ops", &[], true), None);
    clean(n);
}

#[test]
fn publish_output_lines_and_json() {
    let pin = [7u8; 32];
    let lines = space::publish_lines("db1", "ops", Some(&pin), false, true);
    assert_eq!(lines[0], "Published db1 to ops");
    assert!(lines[1].starts_with("Host key fingerprint SHA256:"));
    assert_eq!(lines[2], "Your own copy of db1 is kept, also shared in ops");
    let moved = space::publish_lines("db1", "ops", None, true, true);
    assert_eq!(moved.len(), 3);
    assert_eq!(
        space::publish_lines("db1", "ops", Some(&pin), false, false),
        vec!["Nothing to update".to_string()]
    );
    let v = space::published_json(&[
        ("db1".into(), [1u8; 16], Some(pin)),
        ("db2".into(), [2u8; 16], None),
    ]);
    assert_eq!(
        v,
        json!({"published":[
            {"host":"db1","uid":"01".repeat(16),"pin":"07".repeat(32)},
            {"host":"db2","uid":"02".repeat(16),"pin":null}
        ]})
    );
    for l in &lines {
        clean(l);
    }
}

#[test]
fn unpublish_unmapped_is_nothing_to_remove() {
    assert_eq!(space::unpublish_step(None), space::UnpublishStep::Nothing);
    assert_eq!(space::NOTHING_TO_REMOVE, "Nothing to remove");
    assert_eq!(
        space::unpublish_step(Some([9u8; 16])),
        space::UnpublishStep::Delete([9u8; 16])
    );
}

#[test]
fn review_json_shape() {
    let g = space::ReviewJson {
        group: "g1".into(),
        summary: "3 hosts changed".into(),
        count: 3,
        author: "Ivan".into(),
        paged: false,
    };
    assert_eq!(
        serde_json::to_value([&g]).unwrap(),
        json!([{"group":"g1","summary":"3 hosts changed","count":3,"author":"Ivan","paged":false}])
    );
    assert_eq!(
        space::review_line(&g),
        "g1  3 changes by Ivan: 3 hosts changed"
    );

    // one action at a time, never approve-all
    assert_eq!(space::review_target(None, None), Ok(None));
    assert_eq!(
        space::review_target(Some("g1"), None),
        Ok(Some((true, "g1".to_string())))
    );
    assert_eq!(
        space::review_target(None, Some("g2")),
        Ok(Some((false, "g2".to_string())))
    );
    assert!(space::review_target(Some("g1"), Some("g2")).is_err());
    let all = space::review_target(Some("all"), None).unwrap_err();
    assert_eq!(
        all,
        "Can't approve changes: name the group; there is no approve-all. Look at each group first. sshub team review."
    );
    assert!(space::review_target(None, Some("")).is_err());
    clean(&all);
}

// ------------------------------------------------------------------- hub

#[test]
fn hub_rekey_partial_failure_exit_one() {
    let a = DomainId([1; 8]);
    let b = DomainId([2; 8]);
    let c = DomainId([3; 8]);
    let part = hubcmd::rekey_outcome(&[(a, true), (b, false), (c, true)]);
    assert_eq!(part.exit_code(), 1);
    assert_eq!(part.done, 2);
    assert_eq!(
        part.failure.as_deref(),
        Some("Can't finish moving to the new Hub: 1 of 3 parts failed. Run the same command again, it resumes. sshub team hub-rekey --claim <string>.")
    );
    assert_eq!(
        serde_json::to_value(&part.domains).unwrap(),
        json!([
            {"domain":"0101010101010101","done":true},
            {"domain":"0202020202020202","done":false},
            {"domain":"0303030303030303","done":true}
        ])
    );
    let all = hubcmd::rekey_outcome(&[(a, true), (b, true)]);
    assert_eq!(all.exit_code(), 0);
    assert_eq!(all.failure, None);
    assert_eq!(all.done, 2);
    clean(part.failure.as_deref().unwrap());
}

#[test]
fn export_roster_lines_are_wire_ops() {
    let lines =
        hubcmd::roster_lines(&[(b"abc".to_vec(), [7u8; 64]), (vec![0xff, 0x00], [9u8; 64])])
            .unwrap();
    let back: Vec<crate::sync::protocol::WireOp> = lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(back[0].canonical, b"abc");
    assert_eq!(back[0].sig, [7u8; 64]);
    assert_eq!(back[1].canonical, vec![0xff, 0x00]);
}

#[test]
fn role_cosign_text_for_a_third_admin_is_plain() {
    let t = members::role_cosign_text(false);
    assert_eq!(
        t,
        "Can't add an admin: adding another admin needs a second admin's signature, which comes with a newer sshub. Nothing was changed."
    );
    assert!(is_clean(&t).is_ok(), "{t}");
}

#[test]
fn device_cut_always_defers_to_the_authority() {
    // `--device`, whoever's device: no member-level refusal. An admin cutting a recovery device of
    // the owner (design 4.3 rule d) is not "removing the owner".
    for _ in 0..1 {
        assert!(!members::member_precheck_applies(Some("0123456789abcdef")));
    }
    // a whole-member removal keeps the member-level refusals
    assert!(members::member_precheck_applies(None));
    // ... including the owner one that used to block the recovery-device cut by an admin
    let f = facts(Some(Role::Admin), Role::Owner);
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::IsOwner));
    // the sole owner removing his whole own member is still the last-owner refusal
    let mut f = facts(Some(Role::Owner), Role::Owner);
    f.signer_is_target = true;
    f.active_owners = 1;
    assert_eq!(members::remove_refusal(&f), Some(RemoveRefusal::LastOwner));
}

#[test]
fn a_cancel_from_a_never_owner_device_gets_the_plain_refusal() {
    use crate::team::roster::Refused;
    let void = anyhow::Error::new(Refused {
        code: "seq",
        held: false,
    });
    let e = members::transfer_error(TransferMode::Cancel, void);
    let r = e
        .downcast_ref::<crate::cli::team_cmd::Refusal>()
        .expect("a refusal");
    assert_eq!(
        r.0,
        "Can't transfer ownership: only a device of the owner at the time of the proposal can cancel it. Ask the owner."
    );
    assert!(is_clean(&r.0).is_ok());
    // any other failure, or `seq` in another mode, keeps the generic words (never a raw code)
    let other = members::transfer_error(
        TransferMode::Confirm,
        anyhow::Error::new(Refused {
            code: "seq",
            held: false,
        }),
    );
    let r = other
        .downcast_ref::<crate::cli::team_cmd::Refusal>()
        .unwrap();
    assert!(!r.0.contains("team-void"), "{}", r.0);
}

#[test]
fn add_device_texts() {
    use crate::cli::team_cmd::space::add_device_text;
    assert_eq!(add_device_text("Maria", 0), "Nothing to add.");
    assert_eq!(add_device_text("Maria", 1), "Added Maria to 1 space.");
    assert_eq!(add_device_text("Maria", 3), "Added Maria to 3 spaces.");
}

fn failed_round(why: &str) -> anyhow::Result<crate::team::client::TeamRoundReport> {
    Ok(crate::team::client::TeamRoundReport {
        team: DomainId([1; 8]),
        per_space: Vec::new(),
        roster: Err(why.to_string()),
        hub_reachable: false,
        update_needed: None,
        rollback: None,
    })
}

#[test]
fn a_failed_round_is_said_plainly_and_the_verb_still_succeeds() {
    use crate::cli::team_cmd::delivery_of;
    let team = DomainId([1; 8]);
    // the Hub could not be reached: undelivered, with the plain line and the sync command
    let d = delivery_of(&failed_round("offline: connection refused"));
    assert!(!d.delivered());
    let note = d.note(&team).unwrap();
    assert_eq!(
        note,
        "Saved here, but the Hub did not get it yet (offline: connection refused). It goes out with your next sync: sshub sync-now --team 0101010101010101."
    );
    assert!(is_clean(&note).is_ok(), "{note}");
    // an error before any round result is the same
    let e = delivery_of(&Err(anyhow::anyhow!("no route")));
    assert!(e.note(&team).unwrap().contains("(no route)"));
    // a raw reason code inside the reason never reaches the line
    let raw = delivery_of(&failed_round("refused: team-void:equal-rank"));
    assert!(!raw.note(&team).unwrap().contains("team-void"));
    // --json always carries the flag
    assert_eq!(
        d.json(json!({"ops": ["aa"]})),
        json!({"ops": ["aa"], "delivered": false})
    );
    // delivered: nothing is said and the json is untouched
    let ok = delivery_of(&Ok(crate::team::client::TeamRoundReport {
        team,
        per_space: Vec::new(),
        roster: Ok(Default::default()),
        hub_reachable: true,
        update_needed: None,
        rollback: None,
    }));
    assert!(ok.delivered());
    assert_eq!(ok.note(&team), None);
    assert_eq!(
        ok.json(json!({"ops": []})),
        json!({"ops": [], "delivered": true})
    );
}

#[test]
fn publish_json_carries_delivered_like_the_other_verbs() {
    use crate::cli::team_cmd::delivery_of;
    let items = [("db1".to_string(), [1u8; 16], None)];
    let base = space::published_json(&items);
    let bad = delivery_of(&failed_round("offline: no route")).json(base.clone());
    assert_eq!(bad["delivered"], false);
    assert_eq!(bad["published"], base["published"]);
    let ok = delivery_of(&Ok(crate::team::client::TeamRoundReport {
        team: DomainId([1; 8]),
        per_space: Vec::new(),
        roster: Ok(Default::default()),
        hub_reachable: true,
        update_needed: None,
        rollback: None,
    }))
    .json(base);
    assert_eq!(ok["delivered"], true);
}
