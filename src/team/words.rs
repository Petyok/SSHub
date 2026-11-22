//! The words a user sees (design 7). Internal vocabulary never reaches the
//! screen; every refusal has one shape: `Can't <action>: <reason>. <who can
//! change it>. <the one command>.`
//!
//! "share" is internal and "space" is the user word, but "shared" and
//! "sharing" are ordinary English ("shared servers") and different words for
//! the lint: only whole-word matches of the entries of [`BANNED`] count.

use sshub_sync_proto::team::Role;

/// Words that are never shown to a user, lower case. `tests/ui_words.rs` keeps
/// a copy of this list (an integration test cannot reach the crate's items);
/// change both together.
pub const BANNED: &[&str] = &[
    "domain",
    "epoch",
    "key_epoch",
    "rank",
    "cut",
    "void",
    "held",
    "basis",
    "relay",
    "overlay",
    "rotation",
    "binding",
    "beacon",
    // ui-words: ok the banned-word list itself
    "seen record",
    "share",
    "roster",
];

/// `Can't <action>: <reason>.` followed by each tail sentence (which carries
/// its own final period), all joined by single spaces.
pub fn cant(action: &str, reason: &str, tail: &[&str]) -> String {
    let reason = humanize(reason);
    let mut out = format!("Can't {action}: {}.", reason.trim_end_matches('.'));
    for sentence in tail {
        out.push(' ');
        out.push_str(sentence);
    }
    out
}

/// What a person reads for a reason code of the team rules (`team-void:<code>`
/// in the op log). `None` for a code this table does not know: the caller
/// falls back to [`VOID_FALLBACK`], a code is never printed.
pub fn void_reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "cosign-later" => {
            "this team needs a second admin's signature for it and this sshub cannot collect it yet. It needs a newer sshub"
        }
        "equal-rank" | "junior-cut-senior" | "cut-dominates" => {
            "that person is an admin, and removing an admin needs the owner or a more senior admin"
        }
        "cut-owner" | "owner-leave" | "no-owner" | "owner-role" => {
            "the owner cannot be removed or changed this way; hand over ownership first"
        }
        "role" | "not-member" | "not-own-member" | "not-target" | "approver" | "not-approver"
        | "creator" | "not-genesis" | "genesis-signer" | "genesis-not-creator" => {
            "you are not allowed to do that in this team"
        }
        "role-above-invite" | "spaces-above-invite" | "invite-for-member" | "for-member" => {
            "that is more than the invite allows"
        }
        "invite" | "invite-used" | "duplicate-invite" => "that invite was already used or has expired",
        "duplicate-device" | "duplicate-share" | "member-id" | "share-id" | "uid" => {
            "that already exists in this team"
        }
        "cap-devices" | "cap-member" => "the team is at its limit for that",
        "no-such-member" | "team-id" => "there is no such member in this team",
        "few-admins" | "k" => "the team has too few admins for that",
        "stale-view" => "your view of the team is out of date",
        "format-newer" => "this change needs a newer sshub",
        "held" => "this change waits for an admin's review first",
        "recovery-conflict" | "recovery-exists" | "recovery-lineage" | "not-recovery"
        | "not-recovery-cut" => "the recovery phrase rules do not allow that",
        "cut" | "cut-basis" | "cut-conflict" | "cut-device" | "cut-head" | "cut-relay"
        | "not-a-cut" | "removal" | "relay" | "rejected" | "cancelled" | "conflict" | "fork"
        | "domain" | "seq" | "bad-basis" | "bad-propose" | "new-owner" | "owner-seen"
        | "creds-later" | "hub-conflict" | "hub-generation" | "hub-prev" | "argon2-profile" => {
            "the team does not allow this change"
        }
        _ => return None,
    })
}

/// The reason for a code that has no entry of its own.
pub const VOID_FALLBACK: &str = "the team does not allow this change";

/// Replace every `team-void:<code>` in `text` with its words, so a raw reason
/// code never reaches a screen, however an error was wrapped on its way.
pub fn humanize(text: &str) -> String {
    const MARK: &str = "team-void:";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        out.push_str(&rest[..at]);
        let after = &rest[at + MARK.len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .unwrap_or(after.len());
        out.push_str(void_reason(&after[..end]).unwrap_or(VOID_FALLBACK));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The word used on the command line and in JSON.
pub fn role_name(r: Role) -> &'static str {
    match r {
        Role::Owner => "owner",
        Role::Admin => "admin",
        Role::Writer => "writer",
        Role::Reader => "reader",
        Role::Relay => "relay",
    }
}

/// A role a verb may assign: owner and relay are never typed.
pub fn parse_role(s: &str) -> Option<Role> {
    match s {
        "admin" => Some(Role::Admin),
        "writer" => Some(Role::Writer),
        "reader" => Some(Role::Reader),
        _ => None,
    }
}

/// Every role word of [`role_name`], for the one verb that may name an owner.
pub fn parse_role_any(s: &str) -> Option<Role> {
    match s {
        "owner" => Some(Role::Owner),
        "relay" => Some(Role::Relay),
        _ => parse_role(s),
    }
}

/// What a role lets a person do, in plain words (design 7).
pub fn role_phrase(r: Role) -> &'static str {
    match r {
        Role::Owner => "Owner",
        Role::Admin => "Can use servers and passwords, add or change servers, and manage members",
        Role::Writer => "Can use servers and passwords, and add or change servers",
        Role::Reader => "Can use servers and passwords",
        Role::Relay => "Carries updates between the team's computers and reads nothing",
    }
}

/// `YYYY-MM-DD HH:MM`, UTC.
pub fn fmt_time(ts: i64) -> String {
    let full = crate::sync::hub::utc(ts);
    full.trim_end_matches(" UTC").to_string()
}

/// A span in the largest whole unit: "just now", "5 minutes", "3 days".
pub fn age(secs: i64) -> String {
    let (n, unit) = match secs {
        s if s < 60 => return "just now".to_string(),
        s if s < 3_600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3_600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// How long ago, ready for a sentence: "just now" or "5 minutes ago" (never "just now ago").
pub fn ago(secs: i64) -> String {
    match age(secs).as_str() {
        "just now" => "just now".to_string(),
        span => format!("{span} ago"),
    }
}

/// The refusal for a feature that does not work on team servers in Stage 1.
pub fn team_feature_off(feature: &str) -> String {
    format!(
        "Not available on team servers yet: a later sshub adds {feature} for team servers. Nothing was changed."
    )
}

/// The question asked on every run of `connect --share-net` to a team server.
pub fn share_net_question(host: &str, space: &str, added_by: &str) -> String {
    format!(
        "Let {host} in {space} use this computer's network? {added_by} added this server. For this \
         session it will reach the internet through this computer's network (web ports only), and \
         any user on that server can use it. [y/N]"
    )
}

/// `--share-net` on a team server without a terminal to ask on.
pub fn share_net_needs_terminal(qualified: &str) -> String {
    cant(
        &format!("connect to {qualified}"),
        "sharing your network needs your yes on a terminal",
        &["Run it in a terminal.", "Nothing was sent."],
    )
}

fn is_word_char(c: char) -> bool {
    // A hyphen joins command and flag words (`export-roster`, `--cut`), fixed by the contract.
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// `Err(word)` for the first banned word found as a whole word, ignoring case.
pub fn is_clean(text: &str) -> Result<(), String> {
    let lower = text.to_lowercase();
    for word in BANNED {
        let mut from = 0;
        while let Some(at) = lower[from..].find(word) {
            let start = from + at;
            let end = start + word.len();
            let before = lower[..start].chars().next_back();
            let after = lower[end..].chars().next();
            if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
                return Err((*word).to_string());
            }
            from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    Ok(())
}
