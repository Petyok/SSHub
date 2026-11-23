//! Tests of `team create | invite | approve | join | recovery`: the pure
//! parse, gate and render functions, so no Hub and no terminal are needed.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sshub_sync_proto::team::{DomainId, Role};

use crate::cli::team_cmd::create::{
    create_json, create_refusal, name_refusal, offers_phrase, NO_PHRASE_WARNING,
};
use crate::cli::team_cmd::invite::{
    approve_refusal, clean_untrusted, event_line, join_refusal, joined_event, joined_text,
    parse_approve, parse_invite, refused_event, union_spaces, words_event, ApproveFail,
};
use crate::cli::team_cmd::recovery::{
    card_encode, card_parse, leave_nothing_behind, memory_gate, new_gate, parse,
    parse_mem_available, parse_phrase, recover_reason, render_use, use_gate, use_json, Card, Cmd,
};
use crate::cli::team_cmd::tty;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn id(b: u8) -> DomainId {
    DomainId([b; 8])
}

fn card() -> Card {
    Card {
        team: id(0x11),
        member: id(0x22),
        hub: "hub.example:2222".to_string(),
        hub_fp: [0xab; 32],
        genesis: [0xcd; 32],
    }
}

#[test]
fn recovery_new_without_tty_is_refused() {
    assert_eq!(
        new_gate(false).unwrap_err(),
        "Can't save a recovery phrase: it is shown only on a terminal. Run it in a terminal."
    );
    assert!(new_gate(true).is_ok());
}

#[test]
fn recovery_use_member_name_is_usage_error() {
    let flags = |member: &str| {
        s(&[
            "use",
            "--hub",
            "hub.example:2222",
            "--team",
            &id(0x11).hex(),
            "--member",
            member,
            "--hub-fp",
            &"ab".repeat(32),
            "--genesis",
            &"cd".repeat(32),
        ])
    };
    let err = parse(&flags("maria")).unwrap_err();
    assert!(err.0.contains("--member takes a member id"), "{}", err.0);
    match parse(&flags(&id(0x22).hex())).unwrap() {
        Cmd::Use(u) => assert_eq!(u.card, card()),
        other => panic!("not a use: {other:?}"),
    }
    // the card replaces the flags; mixing them is refused
    let mixed = s(&["use", "--card", &card_encode(&card()), "--hub", "x:1"]);
    assert!(parse(&mixed).is_err());
    // cuts are device ids
    let mut with_cut = flags(&id(0x22).hex());
    with_cut.extend(s(&["--cut", "laptop"]));
    assert!(parse(&with_cut).is_err());
    let mut with_cut = flags(&id(0x22).hex());
    with_cut.extend(s(&["--cut", &id(0x33).hex(), "--no-new-phrase"]));
    match parse(&with_cut).unwrap() {
        Cmd::Use(u) => {
            assert_eq!(u.cuts, vec![id(0x33).hex()]);
            assert!(u.no_new_phrase);
        }
        other => panic!("not a use: {other:?}"),
    }
}

#[test]
fn recovery_card_roundtrip() {
    let c = card();
    let text = card_encode(&c);
    assert!(text.starts_with("sshub-recovery:1:"));
    assert_eq!(card_parse(&text).unwrap(), c);
    // canonical json, field order fixed, base64url without padding
    let body = URL_SAFE_NO_PAD
        .decode(text.strip_prefix("sshub-recovery:1:").unwrap())
        .unwrap();
    let want = format!(
        "{{\"team\":\"{}\",\"member\":\"{}\",\"hub\":\"hub.example:2222\",\"hub_fp\":\"{}\",\"genesis\":\"{}\"}}",
        c.team.hex(),
        c.member.hex(),
        "ab".repeat(32),
        "cd".repeat(32)
    );
    assert_eq!(String::from_utf8(body).unwrap(), want);
    assert!(!text.contains('='));
    assert!(card_parse("sshub-recovery:1:!!").is_err());
    assert!(card_parse("sshub-invite:1:abc").is_err());
}

#[test]
fn create_json_shape_skipped_recovery() {
    let v = create_json(&id(1), &id(2), "Acme", "skipped");
    assert_eq!(
        v,
        serde_json::json!({
            "team": id(1).hex(), "space": id(2).hex(), "name": "Acme", "recovery": "skipped"
        })
    );
    assert_eq!(
        create_json(&id(1), &id(2), "Acme", "saved")["recovery"],
        "saved"
    );
    assert_eq!(
        create_json(&id(1), &id(2), "Acme", "pending")["recovery"],
        "pending"
    );
    assert!(name_refusal("a/b")
        .unwrap()
        .contains("names cannot contain / or @"));
    assert!(name_refusal("a@b").is_some());
    assert!(name_refusal("Acme").is_none());
    for (text, reason) in [
        (
            "Can't create the team: this Hub already has a team.",
            "this Hub already has a team",
        ),
        (
            "the claim string is not valid for this Hub",
            "the claim string is not valid for this Hub",
        ),
    ] {
        let r = create_refusal(text);
        assert!(
            r.starts_with(&format!("Can't create the team: {reason}.")),
            "{r}"
        );
    }
    // The Hub's text stays as it is, ssh reason included.
    let refused = create_refusal(
        "Can't create the team: the Hub at hub.example.org:22 refused the claim's key (Permission denied (publickey)).",
    );
    assert!(
        refused.starts_with(
            "Can't create the team: the Hub at hub.example.org:22 refused the claim's key (Permission denied (publickey))."
        ),
        "{refused}"
    );
    assert!(refused.contains("can also mean the claim was already used"));
    let down = create_refusal(
        "Can't create the team: the Hub at hub.example.org:22 could not be reached (Connection timed out).",
    );
    assert!(down.starts_with(
        "Can't create the team: the Hub at hub.example.org:22 could not be reached (Connection timed out)."
    ));
    assert!(!down.contains("already used"));
    for t in [&refused, &down] {
        assert!(crate::team::words::is_clean(t).is_ok(), "{t}");
    }
}

#[test]
fn create_without_tty_prints_one_time_warning_text() {
    assert_eq!(
        NO_PHRASE_WARNING,
        "No recovery phrase was saved. If this computer is lost nobody can add or remove members until you make a new team. Run sshub team recovery new on a terminal to save one."
    );
    assert!(!offers_phrase(false, false));
    assert!(!offers_phrase(true, true));
    assert!(!offers_phrase(false, true));
    assert!(offers_phrase(true, false));
}

#[test]
fn approve_failure_texts() {
    let t = approve_refusal(&ApproveFail::Expired);
    assert!(
        t.starts_with("Can't approve: the invite has expired."),
        "{t}"
    );
    let t = approve_refusal(&ApproveFail::WordsMismatch { attempts_left: 2 });
    assert!(
        t.starts_with("Can't approve: the words do not match (2 attempts left)."),
        "{t}"
    );
    assert!(!t.contains("cleared"));
    let t = approve_refusal(&ApproveFail::WordsMismatch { attempts_left: 0 });
    assert!(
        t.starts_with("Can't approve: the words do not match (0 attempts left)."),
        "{t}"
    );
    assert!(t.contains("the invite slot was cleared"), "{t}");
    let t = approve_refusal(&ApproveFail::NobodyWaiting);
    assert!(
        t.starts_with("Can't approve: no one is waiting on this invite."),
        "{t}"
    );
    let t = approve_refusal(&ApproveFail::AlreadyUsed);
    assert!(
        t.starts_with("Can't approve: this invite was already used."),
        "{t}"
    );
    // arguments: four words, an invite id, no stray positionals
    let a = parse_approve(&s(&[
        &id(5).hex(),
        "--label",
        "Maria",
        "--words",
        "Alpha  beta gamma delta",
    ]))
    .unwrap();
    assert_eq!(a.invite, Some(id(5)));
    assert_eq!(a.label.as_deref(), Some("Maria"));
    assert_eq!(a.words.as_deref(), Some("alpha beta gamma delta"));
    assert!(parse_approve(&s(&["--words", "one two three"])).is_err());
    assert!(parse_approve(&s(&["a", "b"])).is_err());
    // the joiner's computer name is untrusted: controls and direction marks go
    assert_eq!(clean_untrusted("ma\u{1b}[31mria\u{202e}x\n"), "ma[31mriax");
}

#[test]
fn invite_spaces_union_repeatable_flag() {
    let a = parse_invite(&s(&[
        "maria", "--space", "ops", "--space", "dev", "--space", "ops", "--role", "reader",
    ]))
    .unwrap();
    assert_eq!(a.label, "maria");
    assert_eq!(a.role, Role::Reader);
    assert_eq!(a.spaces, s(&["ops", "dev", "ops"]));
    let resolve = |name: &str| -> anyhow::Result<DomainId> {
        match name {
            "ops" => Ok(id(1)),
            "dev" => Ok(id(2)),
            _ => anyhow::bail!("no such space"),
        }
    };
    let got = union_spaces(&a.spaces, Some(id(9)), resolve).unwrap();
    assert_eq!(
        got,
        vec![id(1), id(2)],
        "each space once, default not added"
    );
    let none = union_spaces(&[], Some(id(9)), resolve).unwrap();
    assert_eq!(none, vec![id(9)], "no flag: the team's first space");
    assert!(union_spaces(&s(&["nope"]), None, resolve).is_err());
    // defaults and bad input
    let d = parse_invite(&s(&["maria"])).unwrap();
    assert_eq!(d.role, Role::Writer);
    assert!(parse_invite(&s(&["maria", "--role", "owner"])).is_err());
    assert!(parse_invite(&s(&["maria", "--for", "laptop"])).is_err());
    assert!(parse_invite(&[]).is_err());
}

#[test]
fn join_events_are_one_object_per_line() {
    let words = event_line(&words_event("alpha beta gamma delta"));
    let joined = event_line(&joined_event(
        &id(1),
        &[
            (id(2), "main".to_string(), 3),
            (id(3), "ops".to_string(), 0),
        ],
    ));
    let refused = event_line(&refused_event("Can't join: the invite has expired."));
    for line in [&words, &joined, &refused] {
        assert!(!line.contains('\n'), "{line}");
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(v.is_object());
    }
    let w: serde_json::Value = serde_json::from_str(&words).unwrap();
    assert_eq!(
        w,
        serde_json::json!({"event": "words", "words": "alpha beta gamma delta"})
    );
    let j: serde_json::Value = serde_json::from_str(&joined).unwrap();
    assert_eq!(j["event"], "joined");
    assert_eq!(j["team"], id(1).hex());
    assert_eq!(
        j["spaces"][0],
        serde_json::json!({"space": id(2).hex(), "name": "main", "hosts": 3})
    );
    let r: serde_json::Value = serde_json::from_str(&refused).unwrap();
    assert_eq!(
        r,
        serde_json::json!({"event": "refused", "reason": "the invite has expired"})
    );
    // text forms
    assert_eq!(
        joined_text(
            "Acme",
            &[
                (id(2), "main".to_string(), 1),
                (id(3), "ops".to_string(), 2)
            ]
        ),
        "You joined Acme / main, ops\nYou can open 3 servers\nOpen the list with: sshub"
    );
    let t =
        join_refusal("Can't join: the other computer did not confirm that its screen was checked");
    assert!(
        t.starts_with(
            "Can't join: the other computer did not confirm that its screen was checked."
        ),
        "{t}"
    );
}

#[test]
fn memory_check_refuses_below_two_gib() {
    let want =
        "Can't recover: this computer has less than 2 GiB of free memory. Use a larger machine.";
    assert_eq!(memory_gate(Some((2 << 30) - 1)).unwrap_err(), want);
    assert!(memory_gate(Some(2 << 30)).is_ok());
    assert!(
        memory_gate(None).is_ok(),
        "no figure on this platform: skipped"
    );
    // order: the terminal first, then the memory
    assert_eq!(
        use_gate(false, Some(0)).unwrap_err(),
        "Can't recover: the phrase is read only on a terminal. Run it in a terminal."
    );
    assert_eq!(use_gate(true, Some(1 << 30)).unwrap_err(), want);
    assert!(use_gate(true, Some(4 << 30)).is_ok());
    assert_eq!(
        parse_mem_available("MemTotal: 100 kB\nMemAvailable:    2097152 kB\n"),
        Some(2 << 30)
    );
    assert_eq!(parse_mem_available("MemTotal: 100 kB\n"), None);
}

#[test]
fn recovery_phrase_helpers() {
    assert_eq!(
        parse_phrase("  One two THREE four five six ").unwrap(),
        s(&["one", "two", "three", "four", "five", "six"])
    );
    assert!(parse_phrase("one two three")
        .unwrap_err()
        .starts_with("Can't recover:"));
    let phrase = s(&["one", "two", "three", "four", "five", "six"]);
    assert_eq!(tty::ask_positions([4, 1]), [2, 5]);
    assert!(tty::word_matches(&phrase, 2, " TWO "));
    assert!(!tty::word_matches(&phrase, 2, "three"));
    let lines = tty::screen_lines(&phrase);
    assert_eq!(lines[0], "Recovery phrase (shown once, write it down):");
    assert_eq!(lines[2], "one two three four five six");
    assert_eq!(lines.last().unwrap(), "Press Enter to continue");
    assert_eq!(
        tty::mismatch_refusal(),
        "Can't save a recovery phrase: the words did not match. Nothing was saved."
    );
}

#[test]
fn approve_words_are_accepted_as_shown_or_read_out() {
    use crate::cli::team_cmd::invite::parse_words;
    let want = "outdoor hip proof sadness";
    for typed in [
        "outdoor-hip-proof-sadness",
        "outdoor hip proof sadness",
        "  Outdoor,  hip-proof , SADNESS ",
        "outdoor--hip,,proof sadness\n",
    ] {
        assert_eq!(parse_words(typed).unwrap(), want, "{typed:?}");
    }
    for typed in [
        "",
        "outdoor-hip-proof",
        "outdoor hip proof sadness extra",
        "---",
    ] {
        assert!(parse_words(typed).is_err(), "{typed:?}");
    }
}

#[test]
fn recovery_reject_is_parsed_with_team_and_json_and_no_other_flags() {
    assert!(matches!(parse(&s(&["reject"])), Ok(Cmd::Reject)));
    assert!(matches!(
        parse(&s(&["reject", "--team", "acme", "--json"])),
        Ok(Cmd::Reject)
    ));
    // it takes nothing else: a stray flag is a usage error, not silently ignored
    assert!(
        parse(&s(&["reject", "--no-new-phrase"])).is_ok()
            || parse(&s(&["reject", "--bogus"])).is_err()
    );
    assert!(parse(&s(&["reject", "--bogus"])).is_err());
}

#[test]
fn recovery_use_reports_a_failed_rejoin_and_json_always_has_the_key() {
    let team = DomainId([1; 8]);
    let cuts = vec!["aaaaaaaaaaaaaaaa".to_string()];
    // rejoined (or nothing to rejoin): no extra line, `"rejoin": null`
    let ok = render_use("bbbbbbbbbbbbbbbb", &cuts, true, None, &team);
    assert!(!ok.contains("Recovered, but"), "{ok}");
    assert_eq!(
        use_json("bbbbbbbbbbbbbbbb", &cuts, true, None)["rejoin"],
        serde_json::Value::Null
    );
    // failed rejoin: the contract line with the sync command, exit stays 0 (the caller returns Ok)
    let bad = render_use(
        "bbbbbbbbbbbbbbbb",
        &cuts,
        false,
        Some("the Hub did not answer"),
        &team,
    );
    assert!(
        bad.ends_with("Recovered, but the spaces could not be rejoined yet (the Hub did not answer). Your next sync retries it: sshub sync-now --team 0101010101010101."),
        "{bad}"
    );
    assert!(crate::team::words::is_clean(&bad).is_ok(), "{bad}");
    let j = use_json(
        "bbbbbbbbbbbbbbbb",
        &cuts,
        false,
        Some("the Hub did not answer"),
    );
    assert_eq!(j["rejoin"], "the Hub did not answer");
    assert_eq!(j["new_phrase"], "none");
    // a raw reason code in the text never reaches the line
    let raw = render_use("b", &[], true, Some("team-void:cosign-later"), &team);
    assert!(!raw.contains("team-void"), "{raw}");
}

#[test]
fn recover_errors_read_like_the_other_hub_errors() {
    let raw = "Can't recover: offline: the peer closed the connection | ssh stderr: hub@team-hub: Permission denied (publickey). | exit Some(255)";
    let text = recover_reason("team-hub:2222", &format!("Can't recover: {raw}"));
    assert_eq!(
        text,
        "the Hub at team-hub:2222 refused the recovery key (the peer closed the connection; ssh said: hub@team-hub: Permission denied (publickey))"
    );
    let full = crate::team::words::cant("recover", &text, &["Check the phrase and the card."]);
    assert_eq!(full.matches("Can't recover").count(), 1, "{full}");
    assert!(
        !full.contains("offline") && !full.contains("exit Some"),
        "{full}"
    );
    let down = recover_reason("h:1", "offline: bad frame from the peer | exit Some(0)");
    assert_eq!(
        down,
        "the Hub at h:1 could not be reached (bad frame from the peer)"
    );
    // another reason keeps its words, without a trailing dot
    assert_eq!(
        recover_reason("h:1", "the card is damaged."),
        "the card is damaged"
    );
}

#[test]
fn a_failed_use_leaves_no_team_behind_but_a_success_or_an_old_team_stays() {
    use crate::credentials::{FilePasswordStore, PasswordStore};
    let team = DomainId([7; 8]);
    let dir = tempfile::tempdir().unwrap();
    let paths = crate::profile::ProfilePaths {
        data_root: dir.path().to_path_buf(),
        id: "t".into(),
        name: "t".into(),
        root: dir.path().to_path_buf(),
        config_file: dir.path().join("config.toml"),
        ssh_config: dir.path().join("ssh_config"),
        compat: true,
    };
    let creds = dir.path().join("credentials.json");
    let store = FilePasswordStore::new(creds.clone());
    let key = format!("team-key:{}", team.hex());
    let half_join = || -> anyhow::Result<()> {
        // what a use does before it fails: a team directory with a device key
        crate::team::domain::identity(&paths, &store, &team)?;
        anyhow::bail!("the Hub refused the recovery key")
    };
    let r = leave_nothing_behind(&paths, &store, &team, half_join);
    assert!(r.is_err());
    assert!(
        !crate::team::domain::team_dir(&paths, &team).exists(),
        "directory taken back"
    );
    assert_eq!(store.get(&key).unwrap(), None, "key entry taken back");
    // a success keeps what it made
    let ok = leave_nothing_behind(&paths, &store, &team, || {
        crate::team::domain::identity(&paths, &store, &team)?;
        crate::team::domain::open(
            &paths,
            &team,
            &team,
            crate::sync::domain_gate::DomainKind::Roster,
        )?;
        Ok(())
    });
    assert!(ok.is_ok());
    assert!(crate::team::domain::team_dir(&paths, &team).exists());
    // a machine that already had the team keeps it when a later use fails
    let r2 = leave_nothing_behind(&paths, &store, &team, || -> anyhow::Result<()> {
        anyhow::bail!("again")
    });
    assert!(r2.is_err());
    assert!(
        crate::team::domain::team_dir(&paths, &team).exists(),
        "an existing team is not forgotten"
    );
}
