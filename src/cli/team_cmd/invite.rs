//! `sshub team invite | add-device | approve | join` (plan 3.12, 3.14, 3.15
//! items 4, 6, 7). Each verb is a pure parse, pure renderers and a thin
//! executor, so the texts and shapes are tested without a Hub or a terminal.

use anyhow::Result;
use sshub_sync_proto::team::{Approver, DomainId, InviteId, Role, ShareId, TeamId};

use super::args::{self, Spec};
use super::ctx::Ctx;
use super::{print_json, refuse, tty, Usage};
use crate::team::words::{age, cant, parse_role, role_name, role_phrase};
use crate::team::{invite as engine, join, publish, roster};

/// An invite is valid for 24 hours; the text and the fallback of `expires`.
const INVITE_TTL_SECS: i64 = 24 * 3600;

const INVITE_SPEC: Spec = Spec {
    switches: &[],
    values: &["role", "space", "for"],
};
const APPROVE_SPEC: Spec = Spec {
    switches: &[],
    values: &["label", "words"],
};
const NONE_SPEC: Spec = Spec {
    switches: &[],
    values: &[],
};

// ---- invite ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InviteArgs {
    pub label: String,
    pub role: Role,
    /// Space names or hex16 ids as typed, in order.
    pub spaces: Vec<String>,
    /// The device that must approve (`--for`); none = any admin.
    pub approver: Option<String>,
}

pub(crate) fn parse_invite(args: &[String]) -> Result<InviteArgs, Usage> {
    let p = args::parse(args, &INVITE_SPEC)?;
    let label = p.exactly(
        1,
        "sshub team invite <label> [--role admin|writer|reader] [--space S]... [--for <device>]",
    )?[0]
        .clone();
    let role = match p.value("role") {
        None => Role::Writer,
        Some(s) => match parse_role(s) {
            Some(r) => r,
            None => return Err(Usage("--role is one of admin, writer, reader".to_string())),
        },
    };
    let approver = match p.value("for") {
        None => None,
        Some(d) => {
            DomainId::parse(d).map_err(|e| Usage(format!("--for takes a device id: {e}")))?;
            Some(d.to_string())
        }
    };
    Ok(InviteArgs {
        label,
        role,
        spaces: p.values("space").to_vec(),
        approver,
    })
}

/// The union of the `--space` selectors, each resolved once, in order; the
/// default space when none was given.
pub(crate) fn union_spaces(
    selectors: &[String],
    default: Option<ShareId>,
    mut resolve: impl FnMut(&str) -> Result<ShareId>,
) -> Result<Vec<ShareId>> {
    let mut out: Vec<ShareId> = Vec::new();
    for s in selectors {
        let id = resolve(s)?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    if out.is_empty() {
        out.extend(default);
    }
    Ok(out)
}

pub(crate) fn invite_text(link: &str, role: Role) -> String {
    format!(
        "{link}\nvalid for 24 h\n{}: {}",
        role_name(role),
        role_phrase(role)
    )
}

pub(crate) fn invite_json(
    invite: &InviteId,
    link: &str,
    expires: i64,
    role: Role,
    spaces: &[ShareId],
) -> serde_json::Value {
    serde_json::json!({
        "invite": invite.hex(),
        "link": link,
        "expires": expires,
        "role": role_name(role),
        "spaces": spaces.iter().map(ShareId::hex).collect::<Vec<_>>(),
    })
}

/// What the roster says; the 24 h rule only when it cannot be read.
fn expiry_of(ctx: &Ctx, team: &TeamId, invite: &InviteId) -> i64 {
    ctx.roster(team)
        .and_then(|db| roster::invite(&db, invite))
        .ok()
        .flatten()
        .map_or_else(|| ctx.now() + INVITE_TTL_SECS, |r| r.expiry)
}

fn run_invite(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let a = parse_invite(args)?;
    let p = args::parse(args, &INVITE_SPEC)?;
    let team = ctx.team(&p, "invite someone")?;
    let db = ctx.roster(&team)?;
    let default = roster::spaces(&db)?
        .into_iter()
        .min_by_key(|s| s.name != "main")
        .map(|s| s.share);
    let spaces = union_spaces(&a.spaces, default, |s| {
        ctx.space(&team, &db, s, "invite someone")
    })?;
    if spaces.is_empty() {
        return Err(refuse(cant(
            "invite someone",
            "this team has no space yet",
            &[
                "An admin can make one.",
                "Run sshub team space create <name>.",
            ],
        )));
    }
    let approver = a.approver.map_or(Approver::Any, Approver::Device);
    let link = engine::invite_create(
        &ctx.paths,
        ctx.secrets(),
        &team,
        &a.label,
        a.role,
        &spaces,
        approver,
        None,
    )?;
    let text = engine::link_encode(&link);
    let expires = expiry_of(ctx, &team, &link.invite);
    if p.json() {
        print_json(&invite_json(&link.invite, &text, expires, a.role, &spaces))?;
    } else {
        println!("{}", invite_text(&text, a.role));
    }
    Ok(0)
}

// ---- add-device ----

fn run_add_device(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = args::parse(args, &NONE_SPEC)?;
    p.exactly(0, "sshub team add-device")?;
    let team = ctx.team(&p, "add a device")?;
    let link = publish::add_device_invite(&ctx.paths, ctx.secrets(), &team)?;
    let text = engine::link_encode(&link);
    if p.json() {
        print_json(&serde_json::json!({
            "invite": link.invite.hex(),
            "link": text,
            "expires": expiry_of(ctx, &team, &link.invite),
        }))?;
    } else {
        println!("{text}\nvalid for 24 h\nOn the new computer run: sshub team join <link>");
    }
    Ok(0)
}

// ---- approve ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApproveArgs {
    pub invite: Option<InviteId>,
    pub label: Option<String>,
    /// Four lowercase words, single spaces.
    pub words: Option<String>,
}

/// The four words as one normalised string. The words are accepted as the
/// joiner shows them (`outdoor-hip-proof-sadness`) or as they are read out:
/// whitespace, hyphens and commas all separate, extra separators and case are
/// ignored.
pub(crate) fn parse_words(s: &str) -> Result<String, Usage> {
    let w: Vec<String> = s
        .split(|c: char| c.is_whitespace() || c == '-' || c == ',')
        .filter(|x| !x.is_empty())
        .map(str::to_lowercase)
        .collect();
    if w.len() == 4 {
        Ok(w.join(" "))
    } else {
        Err(Usage("--words takes exactly four words".to_string()))
    }
}

pub(crate) fn parse_approve(args: &[String]) -> Result<ApproveArgs, Usage> {
    let p = args::parse(args, &APPROVE_SPEC)?;
    if p.pos.len() > 1 {
        return Err(Usage(
            "usage: sshub team approve [<invite>] [--label L] [--words \"w1 w2 w3 w4\"]"
                .to_string(),
        ));
    }
    let invite = p
        .pos
        .first()
        .map(|s| DomainId::parse(s).map_err(|e| Usage(format!("<invite>: {e}"))))
        .transpose()?;
    let label = p.value("label").map(str::to_string);
    if label.as_deref().is_some_and(|l| l.trim().is_empty()) {
        return Err(Usage("--label must not be empty".to_string()));
    }
    let words = p.value("words").map(parse_words).transpose()?;
    Ok(ApproveArgs {
        invite,
        label,
        words,
    })
}

/// Why `join_approve` failed, in the four kinds of 3.15 item 7.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ApproveFail {
    Expired,
    WordsMismatch { attempts_left: u32 },
    NobodyWaiting,
    AlreadyUsed,
}

pub(crate) fn approve_refusal(f: &ApproveFail) -> String {
    match f {
        ApproveFail::Expired => cant(
            "approve",
            "the invite has expired",
            &[
                "An admin can make a new one.",
                "Run sshub team invite <label>.",
            ],
        ),
        ApproveFail::WordsMismatch { attempts_left } if *attempts_left > 0 => cant(
            "approve",
            &format!("the words do not match ({attempts_left} attempts left)"),
            &[
                "Compare them with the words on the other computer.",
                "Run sshub team approve again.",
            ],
        ),
        ApproveFail::WordsMismatch { attempts_left } => cant(
            "approve",
            &format!("the words do not match ({attempts_left} attempts left)"),
            &[
                "After three wrong tries the invite slot was cleared.",
                "An admin can make a new invite with sshub team invite <label>.",
            ],
        ),
        ApproveFail::NobodyWaiting => cant(
            "approve",
            "no one is waiting on this invite",
            &[
                "The other person must open the link first.",
                "Ask them to run sshub team join <link>, then run sshub team approve.",
            ],
        ),
        ApproveFail::AlreadyUsed => cant(
            "approve",
            "this invite was already used",
            &[
                "An admin can make a new one.",
                "Run sshub team invite <label>.",
            ],
        ),
    }
}

/// Text from the joining computer: no control characters, no direction
/// overrides, bounded.
pub(crate) fn clean_untrusted(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(*c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .take(64)
        .collect()
}

pub(crate) fn render_pending(list: &[join::PendingJoin], now: i64) -> String {
    list.iter()
        .map(|j| {
            format!(
                "{}  {}  (computer name, not verified: {})  waiting {}",
                j.invite.hex(),
                clean_untrusted(&j.label),
                clean_untrusted(&j.joiner_name),
                age((now - j.at).max(0)),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The failure kind of a `join_approve` error, if it is one of the four.
fn approve_fail_of(e: &anyhow::Error) -> Option<ApproveFail> {
    use join::JoinError as E;
    Some(match e.downcast_ref::<E>()? {
        E::Expired => ApproveFail::Expired,
        E::WrongWords { left } => ApproveFail::WordsMismatch {
            attempts_left: *left,
        },
        E::NobodyWaiting => ApproveFail::NobodyWaiting,
        E::AlreadyUsed => ApproveFail::AlreadyUsed,
    })
}

/// Which waiting join: the typed id, the only one, or a choice on a terminal.
fn pick_invite(
    ctx: &Ctx,
    team: &TeamId,
    typed: Option<InviteId>,
) -> Result<(InviteId, Option<join::PendingJoin>)> {
    let pending = join::pending_joins(&ctx.paths, ctx.secrets(), team)?;
    if let Some(id) = typed {
        let hit = pending.into_iter().find(|j| j.invite == id);
        return Ok((id, hit));
    }
    match pending.len() {
        0 => Err(refuse(approve_refusal(&ApproveFail::NobodyWaiting))),
        1 => {
            let j = pending.into_iter().next().expect("one entry");
            Ok((j.invite, Some(j)))
        }
        _ => {
            eprintln!(
                "Several people are waiting:\n{}",
                render_pending(&pending, ctx.now())
            );
            if !tty::is_tty() {
                return Err(Usage(
                    "several people are waiting; say which: sshub team approve <invite>"
                        .to_string(),
                )
                .into());
            }
            let typed = tty::read_line("Which one? Type the first column:")?;
            let id = DomainId::parse(typed.trim()).map_err(|e| Usage(format!("<invite>: {e}")))?;
            let hit = pending.into_iter().find(|j| j.invite == id);
            Ok((id, hit))
        }
    }
}

fn run_approve(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let a = parse_approve(args)?;
    let p = args::parse(args, &APPROVE_SPEC)?;
    let team = ctx.team(&p, "approve")?;
    let (invite, waiting) = pick_invite(ctx, &team, a.invite)?;
    let on_tty = tty::is_tty();
    if let (true, Some(j)) = (on_tty && !p.json(), &waiting) {
        eprintln!(
            "{} is waiting (computer name, not verified: {}).",
            clean_untrusted(&j.label),
            clean_untrusted(&j.joiner_name)
        );
    }
    let label = match a.label {
        Some(l) => l,
        None if on_tty => tty::read_line("Name for this member:")?.trim().to_string(),
        None => return Err(missing("--label")),
    };
    if label.is_empty() {
        return Err(Usage("the name for this member must not be empty".to_string()).into());
    }
    let words = match a.words {
        Some(w) => w,
        None if on_tty => parse_words(&tty::read_line("The four words from the other computer:")?)?,
        None => return Err(missing("--words")),
    };
    let done = join::join_approve(&ctx.paths, ctx.secrets(), &team, &invite, &label, &words)
        .map_err(|e| match approve_fail_of(&e) {
            Some(f) => refuse(approve_refusal(&f)),
            None => refuse(cant(
                "approve",
                &format!("{e:#}"),
                &["Nothing was changed."],
            )),
        })?;
    if p.json() {
        print_json(&serde_json::json!({
            "member": done.member.hex(),
            "device": done.device,
        }))?;
    } else {
        println!("Approved {label}");
    }
    Ok(0)
}

fn missing(flag: &str) -> anyhow::Error {
    Usage(format!(
        "{flag} is needed when there is no terminal to ask on"
    ))
    .into()
}

// ---- join ----

pub(crate) fn parse_join(args: &[String]) -> Result<String, Usage> {
    let p = args::parse(args, &NONE_SPEC)?;
    Ok(p.exactly(1, "sshub team join <link>")?[0].clone())
}

pub(crate) fn words_text(words: &str) -> String {
    format!("Your words: {words}\nWaiting for an admin to approve...")
}

/// The refusal of a join: a reason that already reads `Can't join: ...` is
/// kept, any other becomes one.
pub(crate) fn join_refusal(reason: &str) -> String {
    let r = reason.trim();
    match r.strip_prefix("Can't join: ") {
        Some(rest) => {
            let rest = rest.trim_end_matches('.');
            cant("join", rest, &["Ask the admin for a new invite."])
        }
        None => cant(
            "join",
            r.trim_end_matches('.'),
            &["Ask the admin for a new invite."],
        ),
    }
}

/// The reason without the `Can't join: ` frame (for the JSON event).
pub(crate) fn join_reason(reason: &str) -> String {
    let r = reason.trim();
    r.strip_prefix("Can't join: ")
        .unwrap_or(r)
        .trim_end_matches('.')
        .to_string()
}

fn servers(n: u32) -> String {
    format!("{n} server{}", if n == 1 { "" } else { "s" })
}

/// The first screen after joining (design 7), Stage 1 form: no passwords yet.
pub(crate) fn joined_text(team_name: &str, spaces: &[(ShareId, String, u32)]) -> String {
    let names: Vec<&str> = spaces.iter().map(|s| s.1.as_str()).collect();
    let total: u32 = spaces.iter().map(|s| s.2).sum();
    format!(
        "You joined {team_name} / {}\nYou can open {}\nOpen the list with: sshub",
        names.join(", "),
        servers(total)
    )
}

pub(crate) fn words_event(words: &str) -> serde_json::Value {
    serde_json::json!({"event": "words", "words": words})
}

pub(crate) fn joined_event(team: &TeamId, spaces: &[(ShareId, String, u32)]) -> serde_json::Value {
    serde_json::json!({
        "event": "joined",
        "team": team.hex(),
        "spaces": spaces
            .iter()
            .map(|(s, n, h)| serde_json::json!({"space": s.hex(), "name": n, "hosts": h}))
            .collect::<Vec<_>>(),
    })
}

pub(crate) fn refused_event(reason: &str) -> serde_json::Value {
    serde_json::json!({"event": "refused", "reason": join_reason(reason)})
}

/// One event as one line on stdout.
pub(crate) fn event_line(v: &serde_json::Value) -> String {
    serde_json::to_string(v).expect("a json value serialises")
}

fn run_join(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let link_text = parse_join(args)?;
    let json = args.iter().any(|a| a == "--json");
    let link = match engine::link_parse(&link_text) {
        Ok(l) => l,
        Err(_) => return finish_refused(json, "the link is not valid"),
    };
    let mut on_words = |w: &str| {
        if json {
            println!("{}", event_line(&words_event(w)));
        } else {
            println!("{}", words_text(w));
        }
    };
    let outcome = join::join_request(&ctx.paths, ctx.secrets(), &link, &mut on_words);
    match outcome {
        Ok(join::JoinOutcome::Joined { team, spaces }) => {
            if json {
                println!("{}", event_line(&joined_event(&team, &spaces)));
            } else {
                let name = roster::policy(&ctx.roster(&team)?)?.name;
                println!("{}", joined_text(&name, &spaces));
            }
            Ok(0)
        }
        Ok(join::JoinOutcome::Refused(reason)) => finish_refused(json, &reason),
        Err(e) => finish_refused(json, &format!("{e:#}")),
    }
}

fn finish_refused(json: bool, reason: &str) -> Result<i32> {
    if json {
        println!("{}", event_line(&refused_event(reason)));
        Ok(1)
    } else {
        Err(refuse(join_refusal(reason)))
    }
}

pub fn run(ctx: &Ctx, verb: &str, args: &[String]) -> Result<i32> {
    match verb {
        "invite" => run_invite(ctx, args),
        "add-device" => run_add_device(ctx, args),
        "approve" => run_approve(ctx, args),
        "join" => run_join(ctx, args),
        other => Err(Usage(format!("unknown command {other}")).into()),
    }
}
