//! Shared hosts in the CLI consumers: list, show, connect, exec, session logs,
//! network sharing and saved answers. Pure functions only: no ssh, no tty.

use sshub_sync_proto::team::{ShareId, TeamId};

use crate::cli::context::tests::bootstrapped;
use crate::cli::context::{shadowed_by_personal, HostTarget};
use crate::cli::exec::exec_gate;
use crate::cli::host::{
    connect_gate, format_team_sections, list_items, plain_list, share_net_gate, shared_argv,
    shared_show_text, shared_verb_text, unresolved_text, Gate,
};
use crate::cli::output::host_record_json;
use crate::cli::parse::OutputFormat;
use crate::credentials::PersonalHostId;
use crate::session::auth_prompt::PromptClass;
use crate::session::interactive_auth::SaveTarget;
use crate::session_log::{allocate_team_log_path, host_log_dir_name, team_log_dir};
use crate::team::view::{SessionTarget, SharedHost, SharedHostFields};
use crate::team::words;

const PIN: [u8; 32] = [0xab; 32];

fn shared(space: &str, name: &str, uid: u8, pin: Option<[u8; 32]>, by: &str) -> SharedHost {
    SharedHost {
        team: TeamId::parse("00000000000000a1").unwrap(),
        share: ShareId::parse("00000000000000b2").unwrap(),
        host_uid: [uid; 16],
        space_name: space.to_string(),
        name: name.to_string(),
        fields: SharedHostFields {
            address: "db1.example".to_string(),
            port: Some(2222),
            username: Some("deploy".to_string()),
            proxy_jump: None,
            forward_agent: None,
            remote_command: None,
            transport: None,
            environment: None,
            tags: vec!["prod".to_string()],
            notes: None,
            os_icon: None,
            label: None,
            pin,
        },
        added_by: by.to_string(),
        first_seen: 1_700_000_000,
    }
}

fn json_of(items: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(items).unwrap()
}

#[test]
fn list_json_excludes_shared_unless_team_flag() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = bootstrapped(dir.path(), &["web"]);
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let records = || vec![host_record_json(&ctx.hosts[0], &ctx.store)];

    let without = json_of(&list_items(records(), &[&h], false));
    let arr = without.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "web");
    assert!(arr[0].get("team").is_none());

    let with = json_of(&list_items(records(), &[&h], true));
    let arr = with.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "web");
    assert_eq!(arr[1]["name"], "ops/db1");
    assert_eq!(arr[1]["team"]["space_name"], "ops");
    assert_eq!(arr[1]["team"]["uid"], "01".repeat(16));
}

#[test]
fn plain_list_puts_team_sections_after_the_personal_names() {
    let a = shared("ops", "db1", 1, Some(PIN), "Maria");
    let b = shared("ops", "web", 2, None, "Boris");
    let c = shared("lab", "db1", 3, None, "Anna");
    let text = plain_list(&["alpha", "beta"], &[&a, &b, &c], false);
    assert_eq!(
        text,
        "alpha\nbeta\n\nTeam / lab\n  db1 (03030303, by Anna)  team\n\nTeam / ops\n  db1 (01010101, by Maria)  team\n  web  team"
    );
    // Personal only: byte for byte what it was before.
    assert_eq!(plain_list(&["alpha", "beta"], &[], false), "alpha\nbeta");
    assert_eq!(
        format_team_sections(&[&b], true),
        "Team / ops\n  web  \x1b[2mteam\x1b[0m"
    );
}

#[test]
fn session_log_dir_for_shared() {
    let dir = tempfile::tempdir().unwrap();
    let h = shared("ops", "db1", 7, None, "Maria");
    let got = team_log_dir(dir.path(), &h.team, &h.share, &h.host_uid);
    assert_eq!(
        got,
        dir.path()
            .join("logs")
            .join("team")
            .join("00000000000000a1")
            .join("00000000000000b2")
            .join("07".repeat(16))
    );
    // Never the personal directory of a host with the same name.
    assert_ne!(got, dir.path().join("logs").join("db1"));
    assert_eq!(host_log_dir_name("db1", None), "db1");

    let file = allocate_team_log_path(dir.path(), &h.team, &h.share, &h.host_uid).unwrap();
    assert_eq!(file.parent().unwrap(), got);
    assert!(file.exists());
}

#[test]
fn share_net_asks_every_run_and_never_without_a_terminal() {
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let Gate::Ask(q) = share_net_gate(&h, true) else {
        panic!("a terminal gets the question");
    };
    // plain words: whose server, what is exposed, for how long
    assert!(q.contains("Maria added this server"));
    assert!(q.contains("reach the internet through this computer's network"));
    assert!(q.contains("For this session"));
    assert!(words::is_clean(&q).is_ok(), "{q}");
    // asked again on the next run: the gate holds no memory
    assert_eq!(share_net_gate(&h, true), Gate::Ask(q));
    let refused = share_net_gate(&h, false);
    assert_eq!(
        refused,
        Gate::Refuse(
            "Can't connect to ops/db1: sharing your network needs your yes on a terminal. Run it in a terminal. Nothing was sent."
                .to_string()
        )
    );
    if let Gate::Refuse(t) = refused {
        assert!(words::is_clean(&t).is_ok(), "{t}");
    }
}

/// The value of the FIRST `-o <name>=...` (ssh keeps the first one it reads).
fn first_option<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.windows(2)
        .filter(|w| w[0] == "-o")
        .find_map(|w| w[1].strip_prefix(&format!("{name}=")))
}

#[test]
fn share_net_argv_keeps_the_pin_and_strict_checking() {
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let plain = shared_argv(&h, false).unwrap();
    assert!(!plain.iter().any(|a| a == "-R"));
    let argv = shared_argv(&h, true).unwrap();
    // the reverse forward is there, limited to web ports, no shared master
    let r = argv.iter().position(|a| a == "-R").expect("-R");
    assert_eq!(argv[r + 1], "127.0.0.1:0");
    assert!(first_option(&argv, "PermitRemoteOpen").is_some_and(|v| v.ends_with("*:80 *:443")));
    assert_eq!(first_option(&argv, "ControlPath"), Some("none"));
    // and the pin from the team argv is untouched
    let known = first_option(&argv, "UserKnownHostsFile").expect("pin file");
    let line = crate::team::connect::known_hosts_line(&h.fields.address, h.fields.port, &PIN);
    assert_eq!(std::fs::read_to_string(known).unwrap(), line);
    assert_eq!(first_option(&argv, "StrictHostKeyChecking"), Some("yes"));
    assert_eq!(
        first_option(&argv, "HostKeyAlgorithms"),
        Some("ssh-ed25519")
    );
    // the sidecar of a session (TUI) is built from the same argv: same pin file, strict
    let side = crate::session::share_net::sidecar_argv(
        &argv,
        false,
        crate::session::share_net::PERMIT_REMOTE_OPEN,
    )
    .unwrap();
    assert_eq!(first_option(&side, "UserKnownHostsFile"), Some(known));
    assert_eq!(first_option(&side, "StrictHostKeyChecking"), Some("yes"));
    assert_eq!(
        first_option(&side, "HostKeyAlgorithms"),
        Some("ssh-ed25519")
    );
    for p in [Some(known), first_option(&plain, "UserKnownHostsFile")]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn host_show_shared_json_has_team_object_and_no_secret_keys() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = bootstrapped(dir.path(), &["web"]);
    let personal = json_of(&host_record_json(&ctx.hosts[0], &ctx.store));

    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let text = shared_show_text(&h, OutputFormat::Json).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let obj = v.as_object().unwrap();

    // Same keys as a personal host, plus `team`.
    let mut keys: Vec<&String> = obj.keys().filter(|k| *k != "team").collect();
    let mut personal_keys: Vec<&String> = personal.as_object().unwrap().keys().collect();
    keys.sort();
    personal_keys.sort();
    assert_eq!(keys, personal_keys);

    let team = &v["team"];
    assert_eq!(team["team"], "00000000000000a1");
    assert_eq!(team["space"], "00000000000000b2");
    assert_eq!(team["space_name"], "ops");
    assert_eq!(team["uid"], "01".repeat(16));
    assert_eq!(team["added_by"], "Maria");
    assert_eq!(team["first_seen"], 1_700_000_000);
    assert_eq!(team["pin"], "ab".repeat(32));

    // No secret, no store row.
    assert_eq!(v["name"], "ops/db1");
    assert_eq!(v["source"], "team");
    assert_eq!(v["has_password"], false);
    assert!(v["secret_lookup"].is_null());
    assert!(v["managed_id"].is_null());
    assert!(v["identity"].is_null());
    assert!(!text.contains("private_key") && !text.contains("passphrase"));

    let none = shared("ops", "db2", 2, None, "Maria");
    let v: serde_json::Value =
        serde_json::from_str(&shared_show_text(&none, OutputFormat::Json).unwrap()).unwrap();
    assert!(v["team"]["pin"].is_null());

    let plain = shared_show_text(&h, OutputFormat::Plain).unwrap();
    assert!(plain.starts_with("Host: ops/db1\n"));
    assert!(plain.contains("Added by: Maria"));
}

#[test]
fn host_show_ambiguous_exits_one_with_text() {
    let a = shared("ops", "db1", 1, Some(PIN), "Maria");
    let b = shared("ops", "db1", 2, Some(PIN), "Boris");
    let text = unresolved_text("host show", &HostTarget::Ambiguous(vec![a, b]), "db1").unwrap();
    assert!(text.starts_with("host show: "), "{text}");
    assert!(text.contains("is ambiguous"), "{text}");
    assert!(text.contains("Maria") && text.contains("Boris"), "{text}");

    // A qualified name that matches nothing is "no such host", exit 1, through the real verb.
    assert_eq!(
        unresolved_text("host show", &HostTarget::Unknown, "ops/missing").as_deref(),
        Some("host show: no such host")
    );
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = bootstrapped(dir.path(), &["web"]);
    let args = ["show", "ops/missing"].map(String::from);
    assert_eq!(crate::cli::host::run_host(&mut ctx, &args).unwrap(), 1);
    // A bare unknown name keeps the personal error.
    assert!(unresolved_text("host show", &HostTarget::Unknown, "missing").is_none());
}

#[test]
fn connect_without_tty_and_no_pin_is_refused() {
    let h = shared("ops", "db1", 1, None, "Maria");
    assert_eq!(
        connect_gate(&h, false),
        Gate::Refuse(
            "Can't connect to ops/db1: it has no saved fingerprint yet and there is no terminal to ask. Run it in a terminal."
                .to_string()
        )
    );
    // On a terminal it asks one question and names who added it.
    match connect_gate(&h, true) {
        Gate::Ask(q) => assert_eq!(
            q,
            "Open db1 in ops? It was added by Maria. No saved fingerprint yet. [y/N]"
        ),
        other => panic!("expected a question, got {other:?}"),
    }
    // With a saved fingerprint nothing is asked.
    let pinned = shared("ops", "db1", 1, Some(PIN), "Maria");
    assert_eq!(connect_gate(&pinned, false), Gate::Go);
}

#[test]
fn exec_requires_qualified_name() {
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let bare = exec_gate("db1", &h).unwrap_err();
    assert!(bare.starts_with("Can't run on db1: "), "{bare}");
    assert!(bare.contains("ops/db1"), "{bare}");
    assert!(exec_gate("ops/db1", &h).is_ok());

    // Qualified but not sendable without asking: exec never prompts.
    let unpinned = shared("ops", "db1", 1, None, "Maria");
    let refused = exec_gate("ops/db1", &unpinned).unwrap_err();
    assert!(refused.starts_with("Can't run on ops/db1: "), "{refused}");
}

#[test]
fn save_target_none_for_shared() {
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let target = SessionTarget::Shared {
        domain: h.share,
        host_uid: h.host_uid,
    };
    for class in [PromptClass::Password, PromptClass::Passphrase] {
        assert_eq!(SaveTarget::for_target(&target, class), None);
    }
    let personal = SessionTarget::Personal {
        host_id: PersonalHostId::for_test(7),
        identity_id: None,
    };
    assert_eq!(
        SaveTarget::for_target(&personal, PromptClass::Password),
        Some(SaveTarget::Host(PersonalHostId::for_test(7)))
    );
}

#[test]
fn shared_hop_does_not_resolve_to_personal_row_in_cli() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = bootstrapped(dir.path(), &["db1"]);
    // A hop typed as a team name is matched on the whole string, so the
    // personal host `db1` is not it.
    assert!(crate::app::hop_specs(&ctx.store, &ctx.hosts, "ops/db1").is_empty());
    assert_eq!(
        crate::app::hop_specs(&ctx.store, &ctx.hosts, "db1").len(),
        1
    );
    // And the other way round: the personal name is what shadows the team host.
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    assert!(shadowed_by_personal(&[h], "ops/db1"));
}

#[test]
fn host_change_verbs_refuse_a_team_host_plainly() {
    let h = shared("ops", "db1", 1, Some(PIN), "Maria");
    let t = HostTarget::Shared(h.clone());
    let edit = shared_verb_text("edit", &t, "ops/db1").unwrap();
    assert_eq!(
        edit,
        "Can't edit ops/db1: it is a shared host in ops. Change your personal copy and publish it again with sshub team publish db1 --space ops."
    );
    let del = shared_verb_text("delete", &t, "ops/db1").unwrap();
    assert_eq!(
        del,
        "Can't delete ops/db1: it is a shared host in ops. Take it out of the space with sshub team unpublish ops/db1."
    );
    for verb in ["rename", "duplicate"] {
        let text = shared_verb_text(verb, &t, "db1").unwrap();
        assert!(
            text.starts_with(&format!(
                "Can't {verb} ops/db1: it is a shared host in ops."
            )),
            "{text}"
        );
        assert!(!text.contains("not found"));
    }
    for text in [&edit, &del] {
        assert!(words::is_clean(text).is_ok(), "{text}");
    }
    // two holders: listed the way `host show` lists them
    let other = shared("dev", "db1", 2, Some(PIN), "Boris");
    let amb = shared_verb_text("edit", &HostTarget::Ambiguous(vec![h, other]), "db1").unwrap();
    assert!(amb.starts_with("host edit: db1 is ambiguous: "), "{amb}");
    assert!(amb.contains("ops/db1") && amb.contains("dev/db1"), "{amb}");
    // a personal host, or nothing, is left to the personal verb
    assert!(shared_verb_text("edit", &HostTarget::Unknown, "web1").is_none());
}

#[test]
fn share_net_question_comes_before_the_first_use_question() {
    use crate::cli::host::connect_questions;
    // an unpinned server asks twice on a terminal; the network share is asked first
    let h = shared("ops", "db1", 1, None, "Maria");
    let qs = connect_questions(&h, true, true).unwrap();
    assert_eq!(qs.len(), 2);
    assert!(qs[0].contains("network"), "{}", qs[0]);
    assert!(qs[1].starts_with("Open db1 in ops?"), "{}", qs[1]);
    // without the flag only the first-use question; a pinned server asks nothing
    assert_eq!(connect_questions(&h, false, true).unwrap().len(), 1);
    let pinned = shared("ops", "db1", 1, Some(PIN), "Maria");
    assert!(connect_questions(&pinned, false, true).unwrap().is_empty());
    // no terminal: refused up front, naming the network share first
    let text = connect_questions(&h, true, false).unwrap_err();
    assert!(text.contains("sharing your network"), "{text}");
}
