use sshub_sync_proto::team::Role;

use crate::team::words::{
    age, cant, fmt_time, is_clean, parse_role, parse_role_any, role_name, role_phrase,
    team_feature_off, BANNED,
};

#[test]
fn ui_words_lint_rejects_internal_words() {
    for word in BANNED {
        assert_eq!(
            is_clean(&format!("about the {word} here")),
            Err(word.to_string())
        );
        assert_eq!(
            is_clean(&word.to_uppercase()),
            Err(word.to_string()),
            "{word}"
        );
        assert_eq!(
            is_clean(&format!("({word}).")),
            Err(word.to_string()),
            "{word}"
        );
    }
    // Other words that contain a banned one, and the ordinary English
    // "shared" and "sharing", are allowed (whole words only).
    for ok in [
        "shared servers",
        "sharing a space",
        "cutoff and executive",
        "ranked, frankly",
        "dominant",
        "heldover",
        "a seen list",
        "Can't remove Maria: she is the owner. Ask the owner. Run sshub team owner-transfer.",
    ] {
        assert_eq!(is_clean(ok), Ok(()), "{ok}");
    }
    // The two-word entry needs both words.
    assert_eq!(is_clean("a Seen  record"), Ok(()));
    assert_eq!(is_clean("a Seen Record"), Err("seen record".to_string()));
}

#[test]
fn refusal_pattern() {
    // Every refusal text of plan 3.14 5.1 and 3.15 that needs no other lane,
    // as (action, reason, tail sentences) and the exact text it prints.
    let table: &[(&str, &str, &[&str], &str)] = &[
        (
            "save a recovery phrase",
            "it is shown only on a terminal",
            &["Run it in a terminal."],
            "Can't save a recovery phrase: it is shown only on a terminal. Run it in a terminal.",
        ),
        (
            "remove Maria",
            "your view of the team is 7 minutes old and members added since may be missing",
            &[
                "Run sshub sync-now first, or repeat with --confirm-stale.",
                "Nothing was changed.",
            ],
            "Can't remove Maria: your view of the team is 7 minutes old and members added since may be missing. Run sshub sync-now first, or repeat with --confirm-stale. Nothing was changed.",
        ),
        (
            "remove Maria",
            "this needs a typed confirmation",
            &[
                "Run it in a terminal or repeat with --yes.",
                "Nothing was changed.",
            ],
            "Can't remove Maria: this needs a typed confirmation. Run it in a terminal or repeat with --yes. Nothing was changed.",
        ),
        (
            "publish db1",
            "the space ops already has a host with that name, added by Maria",
            &["Rename yours or ask Maria to change it."],
            "Can't publish db1: the space ops already has a host with that name, added by Maria. Rename yours or ask Maria to change it.",
        ),
        (
            "remove Maria",
            "this team needs a second admin's signature for it and this sshub cannot collect it yet",
            &["It needs a newer sshub.", "Nothing was changed."],
            "Can't remove Maria: this team needs a second admin's signature for it and this sshub cannot collect it yet. It needs a newer sshub. Nothing was changed.",
        ),
        (
            "save a recovery phrase",
            "the words did not match",
            &["Nothing was saved."],
            "Can't save a recovery phrase: the words did not match. Nothing was saved.",
        ),
        (
            "recover",
            "this computer has less than 2 GiB of free memory",
            &["Use a larger machine."],
            "Can't recover: this computer has less than 2 GiB of free memory. Use a larger machine.",
        ),
        (
            "recover",
            "the phrase is read only on a terminal",
            &["Run it in a terminal."],
            "Can't recover: the phrase is read only on a terminal. Run it in a terminal.",
        ),
        (
            "raise the minimum version",
            "5 is newer than this sshub supports (1)",
            &["It needs a newer sshub."],
            "Can't raise the minimum version: 5 is newer than this sshub supports (1). It needs a newer sshub.",
        ),
        (
            "approve",
            "the invite has expired",
            &["Make a new invite with sshub team invite."],
            "Can't approve: the invite has expired. Make a new invite with sshub team invite.",
        ),
        (
            "approve",
            "the words do not match (2 attempts left)",
            &["Ask the other person to read them again."],
            "Can't approve: the words do not match (2 attempts left). Ask the other person to read them again.",
        ),
        (
            "approve",
            "no one is waiting on this invite",
            &["Ask the other person to run sshub team join."],
            "Can't approve: no one is waiting on this invite. Ask the other person to run sshub team join.",
        ),
        (
            "approve",
            "this invite was already used",
            &["Make a new invite with sshub team invite."],
            "Can't approve: this invite was already used. Make a new invite with sshub team invite.",
        ),
        (
            "create the space \"ops\"",
            "a space named ops already exists",
            &["Pick another name."],
            "Can't create the space \"ops\": a space named ops already exists. Pick another name.",
        ),
        (
            "create the team",
            "the claim string is not valid for this Hub",
            &["Ask the Hub admin for a new one."],
            "Can't create the team: the claim string is not valid for this Hub. Ask the Hub admin for a new one.",
        ),
        (
            "remove Maria",
            "you cannot remove the last owner; transfer ownership first",
            &["The owner can change it.", "Run sshub team owner-transfer."],
            "Can't remove Maria: you cannot remove the last owner; transfer ownership first. The owner can change it. Run sshub team owner-transfer.",
        ),
        (
            "save this change",
            "you have reached the limit of 5 000 changes in this space",
            &["Ask an admin to make a fresh copy of the space (team space copy).", "Nothing else is affected."],
            "Can't save this change: you have reached the limit of 5 000 changes in this space. Ask an admin to make a fresh copy of the space (team space copy). Nothing else is affected.",
        ),
        (
            "join",
            "the other computer did not confirm that its screen was checked",
            &["Start again with sshub team join."],
            "Can't join: the other computer did not confirm that its screen was checked. Start again with sshub team join.",
        ),
    ];
    for (action, reason, tail, want) in table {
        let got = cant(action, reason, tail);
        assert_eq!(&got, want);
        assert!(got.starts_with("Can't "), "{got}");
        assert!(got.contains(&format!("{action}: ")), "{got}");
        assert!(got.ends_with('.'), "{got}");
        assert_eq!(is_clean(&got), Ok(()), "{got}");
        assert_eq!(is_clean(want), Ok(()), "{want}");
    }
    // A reason that already ends with a period does not get a second one.
    assert_eq!(cant("do it", "no.", &[]), "Can't do it: no.");
}

#[test]
fn role_phrase_table() {
    let table = [
        (Role::Owner, "owner", "Owner"),
        (
            Role::Admin,
            "admin",
            "Can use servers and passwords, add or change servers, and manage members",
        ),
        (
            Role::Writer,
            "writer",
            "Can use servers and passwords, and add or change servers",
        ),
        (Role::Reader, "reader", "Can use servers and passwords"),
    ];
    for (role, name, phrase) in table {
        assert_eq!(role_name(role), name);
        assert_eq!(role_phrase(role), phrase);
        assert_eq!(parse_role_any(name), Some(role));
    }
    assert_eq!(role_name(Role::Relay), "relay");
    assert_eq!(parse_role_any("relay"), Some(Role::Relay));
    // A verb may assign admin, writer and reader only.
    assert_eq!(parse_role("admin"), Some(Role::Admin));
    assert_eq!(parse_role("writer"), Some(Role::Writer));
    assert_eq!(parse_role("reader"), Some(Role::Reader));
    assert_eq!(parse_role("owner"), None);
    assert_eq!(parse_role("relay"), None);
    assert_eq!(parse_role("Admin"), None);
    assert_eq!(parse_role_any("boss"), None);
    for role in [
        Role::Owner,
        Role::Admin,
        Role::Writer,
        Role::Reader,
        Role::Relay,
    ] {
        assert_eq!(is_clean(role_phrase(role)), Ok(()), "{}", role_phrase(role));
    }
}

#[test]
fn age_and_time_format() {
    for (secs, want) in [
        (-5, "just now"),
        (0, "just now"),
        (59, "just now"),
        (60, "1 minute"),
        (300, "5 minutes"),
        (3_599, "59 minutes"),
        (3_600, "1 hour"),
        (7_200, "2 hours"),
        (86_399, "23 hours"),
        (86_400, "1 day"),
        (3 * 86_400, "3 days"),
        (3 * 86_400 + 86_399, "3 days"),
    ] {
        assert_eq!(age(secs), want, "{secs}");
    }
    assert_eq!(fmt_time(0), "1970-01-01 00:00");
    assert_eq!(fmt_time(1_794_492_239), "2026-11-12 14:03");
    // Leap day.
    assert_eq!(fmt_time(1_709_164_800), "2024-02-29 00:00");
}

#[test]
fn team_feature_off_text() {
    let text = team_feature_off("tunnels");
    assert_eq!(
        text,
        "Not available on team servers yet: a later sshub adds tunnels for team servers. Nothing was changed."
    );
    assert_eq!(is_clean(&text), Ok(()));
}

/// Every code the authority function can void an op with, found in its sources.
fn authority_codes() -> Vec<String> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/team/authority");
    let mut codes = std::collections::BTreeSet::new();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.push(dir.parent().unwrap().join("authority.rs"));
    files.push(dir.parent().unwrap().join("roster.rs"));
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        for pat in ["void(\"", "Void(\"", "code: \""] {
            for part in text.split(pat).skip(1) {
                if let Some(code) = part.split('"').next() {
                    if !code.is_empty()
                        && code
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    {
                        codes.insert(code.to_string());
                    }
                }
            }
        }
    }
    codes.into_iter().collect()
}

#[test]
fn every_reason_code_has_words_and_none_is_printed() {
    let codes = authority_codes();
    assert!(codes.len() > 40, "found {} codes", codes.len());
    for code in &codes {
        let raw = format!("team-void:{code}");
        let text = crate::team::words::humanize(&raw);
        assert!(!text.contains("team-void"), "{code}: {text}");
        assert!(
            crate::team::words::void_reason(code).is_some(),
            "no words for the code {code}"
        );
        // inside a refusal and inside a verb error
        let refusal = cant("approve", &raw, &["Nothing was changed."]);
        assert!(is_clean(&refusal).is_ok(), "{code}: {refusal}");
        assert!(!refusal.contains("team-void"), "{refusal}");
        let e = anyhow::Error::new(crate::team::roster::Refused {
            code: Box::leak(code.clone().into_boxed_str()),
            held: false,
        });
        let (rc, out) = crate::cli::team_cmd::error_text("remove", &e);
        assert_eq!(rc, 1);
        assert!(!out.contains("team-void"), "{code}: {out}");
        assert!(is_clean(&out).is_ok(), "{code}: {out}");
    }
}

#[test]
fn rank_and_cosign_codes_use_the_contract_words() {
    assert_eq!(
        cant("remove bea", "team-void:equal-rank", &[]),
        "Can't remove bea: that person is an admin, and removing an admin needs the owner or a more senior admin."
    );
    assert_eq!(
        cant("approve", "team-void:cosign-later", &["Nothing was changed."]),
        "Can't approve: this team needs a second admin's signature for it and this sshub cannot collect it yet. It needs a newer sshub. Nothing was changed."
    );
    // an unknown code is never printed
    assert_eq!(
        crate::team::words::humanize("x team-void:brand-new-code y"),
        "x the team does not allow this change y"
    );
}
