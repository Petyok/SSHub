//! `sshub team recovery new | use | replace` (plan 3.15 2a, 2b). The phrase is
//! shown and read only on a terminal (`tty`); everything else here is pure
//! parsing, gates and rendering, with a thin executor on top.

use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sshub_sync_proto::team::{DomainId, MemberId, TeamId};

use super::args::{self, Parsed, Spec};
use super::ctx::Ctx;
use super::{print_json, refuse, tty, Usage};
use crate::team::recovery as engine;
use crate::team::words::cant;
use crate::team::{bootstrap, domain, roster};

const CARD_PREFIX: &str = "sshub-recovery:1:";
const MIN_FREE_BYTES: u64 = 2 << 30;
const USAGE: &str = "usage: sshub team recovery new | replace [--no-new-phrase] | reject [--team <id|name>] [--json] | use (--card <card> | --hub <host:port> --team <id> --member <id> --hub-fp <hex> --genesis <hex>) [--cut <device>]... [--no-new-phrase]";

const SPEC: Spec = Spec {
    switches: &["no-new-phrase"],
    values: &["card", "hub", "member", "hub-fp", "genesis", "cut"],
};

/// What the card names: where the team's Hub is and how to check it. Not secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Card {
    pub team: TeamId,
    pub member: MemberId,
    pub hub: String,
    pub hub_fp: [u8; 32],
    pub genesis: [u8; 32],
}

/// Field order is the canonical order of the card.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CardJson {
    team: String,
    member: String,
    hub: String,
    hub_fp: String,
    genesis: String,
}

pub(crate) fn card_encode(c: &Card) -> String {
    let j = CardJson {
        team: c.team.hex(),
        member: c.member.hex(),
        hub: c.hub.clone(),
        hub_fp: hex::encode(c.hub_fp),
        genesis: hex::encode(c.genesis),
    };
    let body = serde_json::to_vec(&j).expect("plain strings serialise");
    format!("{CARD_PREFIX}{}", URL_SAFE_NO_PAD.encode(body))
}

pub(crate) fn card_parse(s: &str) -> Result<Card, String> {
    let b64 = s
        .trim()
        .strip_prefix(CARD_PREFIX)
        .ok_or_else(|| format!("not a recovery card (it starts with {CARD_PREFIX})"))?;
    let raw = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|_| "the recovery card is damaged".to_string())?;
    let j: CardJson =
        serde_json::from_slice(&raw).map_err(|_| "the recovery card is damaged".to_string())?;
    let c = Card {
        team: DomainId::parse(&j.team).map_err(|e| format!("card team: {e}"))?,
        member: DomainId::parse(&j.member).map_err(|e| format!("card member: {e}"))?,
        hub: j.hub,
        hub_fp: hex32("card hub_fp", &j.hub_fp)?,
        genesis: hex32("card genesis", &j.genesis)?,
    };
    check_hub(&c.hub)?;
    Ok(c)
}

fn hex32(what: &str, s: &str) -> Result<[u8; 32], String> {
    hex::decode(s)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| format!("{what} is exactly 64 hex characters"))
}

fn check_hub(hub: &str) -> Result<(), String> {
    match hub.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => Ok(()),
        _ => Err("the Hub address must look like host:port".to_string()),
    }
}

/// What `recovery use` needs, from a card or from the five flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UseArgs {
    pub card: Card,
    /// Old devices to remove (hex16 ids).
    pub cuts: Vec<String>,
    pub no_new_phrase: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cmd {
    New,
    Replace { no_new_phrase: bool },
    Reject,
    Use(UseArgs),
}

fn id16(flag: &str, s: &str) -> Result<DomainId, Usage> {
    DomainId::parse(s).map_err(|e| Usage(format!("--{flag}: {e}")))
}

pub(crate) fn parse(args: &[String]) -> Result<Cmd, Usage> {
    let (sub, rest) = args.split_first().ok_or_else(|| Usage(USAGE.to_string()))?;
    let p = args::parse(rest, &SPEC)?;
    match sub.as_str() {
        "new" => Ok(Cmd::New),
        "replace" => Ok(Cmd::Replace {
            no_new_phrase: p.switch("no-new-phrase"),
        }),
        "reject" => Ok(Cmd::Reject),
        "use" => parse_use(&p).map(Cmd::Use),
        _ => Err(Usage(USAGE.to_string())),
    }
}

fn parse_use(p: &Parsed) -> Result<UseArgs, Usage> {
    let flags = ["hub", "team", "member", "hub-fp", "genesis"];
    let card = match p.value("card") {
        Some(c) => {
            if flags.iter().any(|f| p.value(f).is_some()) {
                return Err(Usage(
                    "--card replaces --hub, --team, --member, --hub-fp and --genesis".to_string(),
                ));
            }
            card_parse(c).map_err(|e| Usage(format!("--card: {e}")))?
        }
        None => {
            let need = |f: &str| {
                p.value(f)
                    .ok_or_else(|| Usage(format!("{USAGE}\n(missing --{f})")))
            };
            let member = need("member")?;
            let member = DomainId::parse(member).map_err(|_| {
                Usage(
                    "--member takes a member id of 16 hex characters, not a name; use --card or look the id up with sshub team members"
                        .to_string(),
                )
            })?;
            let hub = need("hub")?.to_string();
            check_hub(&hub).map_err(|e| Usage(format!("--hub: {e}")))?;
            Card {
                team: id16("team", need("team")?)?,
                member,
                hub,
                hub_fp: hex32("--hub-fp", need("hub-fp")?).map_err(Usage)?,
                genesis: hex32("--genesis", need("genesis")?).map_err(Usage)?,
            }
        }
    };
    let cuts = p
        .values("cut")
        .iter()
        .map(|c| id16("cut", c).map(|_| c.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UseArgs {
        card,
        cuts,
        no_new_phrase: p.switch("no-new-phrase"),
    })
}

/// `recovery new` and any screen that shows a phrase: only on a terminal.
pub(crate) fn new_gate(tty: bool) -> Result<(), String> {
    if tty {
        Ok(())
    } else {
        Err(cant(
            "save a recovery phrase",
            "it is shown only on a terminal",
            &["Run it in a terminal."],
        ))
    }
}

/// `recovery use` gates, in order: terminal, then free memory (`None` = this
/// platform cannot tell, so the check is skipped).
pub(crate) fn use_gate(tty: bool, free_bytes: Option<u64>) -> Result<(), String> {
    if !tty {
        return Err(cant(
            "recover",
            "the phrase is read only on a terminal",
            &["Run it in a terminal."],
        ));
    }
    memory_gate(free_bytes)
}

pub(crate) fn memory_gate(free_bytes: Option<u64>) -> Result<(), String> {
    match free_bytes {
        Some(b) if b < MIN_FREE_BYTES => Err(cant(
            "recover",
            "this computer has less than 2 GiB of free memory",
            &["Use a larger machine."],
        )),
        _ => Ok(()),
    }
}

pub(crate) fn parse_mem_available(meminfo: &str) -> Option<u64> {
    let rest = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kb: u64 = rest.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kb.checked_mul(1024)
}

#[cfg(target_os = "linux")]
fn free_memory_bytes() -> Option<u64> {
    parse_mem_available(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn free_memory_bytes() -> Option<u64> {
    None
}

/// Six lowercase words from what was typed.
pub(crate) fn parse_phrase(line: &str) -> Result<Vec<String>, String> {
    let words: Vec<String> = line.split_whitespace().map(str::to_lowercase).collect();
    if words.len() == 6 {
        Ok(words)
    } else {
        Err(cant(
            "recover",
            "the recovery phrase has six words",
            &["Type all six words in one line."],
        ))
    }
}

pub(crate) fn render_new(card: &str) -> String {
    format!(
        "Recovery phrase saved. sshub asks for it only in sshub team recovery use.\nRecovery card (not secret, it says where your team is): {card}"
    )
}

pub(crate) fn new_json(
    team: &TeamId,
    member: &MemberId,
    recovery_device: &str,
    card: &str,
) -> serde_json::Value {
    serde_json::json!({
        "team": team.hex(),
        "member": member.hex(),
        "recovery_device": recovery_device,
        "card": card,
    })
}

pub(crate) fn use_json(
    device: &str,
    cuts: &[String],
    new_phrase: bool,
    rejoin: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "device": device,
        "cut": cuts,
        "new_phrase": if new_phrase { "saved" } else { "none" },
        // always present: null when the spaces were rejoined (or there were none)
        "rejoin": rejoin,
    })
}

pub(crate) fn render_use(
    device: &str,
    cuts: &[String],
    new_phrase: bool,
    rejoin: Option<&str>,
    team: &TeamId,
) -> String {
    let mut out = format!("This computer is now a device of the team ({device}).");
    for c in cuts {
        out.push_str(&format!("\nRemoved device {c}."));
    }
    out.push_str(if new_phrase {
        "\nThe old phrase no longer works; the new one is saved."
    } else {
        "\nThe old phrase no longer works and no new phrase was saved."
    });
    if let Some(why) = rejoin {
        out.push_str(&format!(
            "\nRecovered, but the spaces could not be rejoined yet ({}). Your next sync retries it: sshub sync-now --team {}.",
            crate::team::words::humanize(why).trim_end_matches('.'),
            team.hex()
        ));
    }
    out
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let json = args.iter().any(|a| a == "--json");
    match parse(args)? {
        Cmd::New => run_new(ctx, args, json),
        Cmd::Replace { no_new_phrase } => run_replace(ctx, args, no_new_phrase, json),
        Cmd::Reject => run_reject(ctx, args, json),
        Cmd::Use(u) => run_use(ctx, &u, json),
    }
}

/// `sshub team recovery reject`: this device vetoes every recovery cut that names it. No terminal is
/// needed and nothing is asked: it is the explicit act of a person who did not start the recovery.
fn run_reject(ctx: &Ctx, args: &[String], json: bool) -> Result<i32> {
    let team = team_of(ctx, args, "reject a recovery")?;
    let me = ctx.identity(&team)?.public().device_id();
    let roster = ctx.roster(&team)?;
    if !roster::members(&roster)?.iter().any(|m| m.device == me) {
        return Err(refuse(cant(
            "reject a recovery",
            "this device is not in the team",
            &["Nothing was changed."],
        )));
    }
    let ops = engine::reject_cuts(&ctx.paths, ctx.secrets(), &team).map_err(|e| {
        refuse(cant(
            "reject a recovery",
            &format!("{e:#}"),
            &["Nothing was changed."],
        ))
    })?;
    let hashes: Vec<String> = ops.iter().map(|o| hex::encode(o.hash())).collect();
    // The veto only counts once the Hub has it: one roster round, now.
    let d = if ops.is_empty() {
        super::Delivery::default()
    } else {
        super::deliver(ctx, &team)
    };
    if json {
        print_json(&d.json(serde_json::json!({ "ops": hashes })))?;
    } else if hashes.is_empty() {
        println!("Nothing to reject.");
    } else {
        for h in &hashes {
            println!("Rejected the recovery: {h}");
        }
    }
    Ok(0)
}

fn team_of(ctx: &Ctx, args: &[String], action: &str) -> Result<TeamId> {
    let p = args::parse(&args[1..], &SPEC)?;
    ctx.team(&p, action)
}

fn run_new(ctx: &Ctx, args: &[String], json: bool) -> Result<i32> {
    new_gate(tty::is_tty()).map_err(refuse)?;
    let team = team_of(ctx, args, "save a recovery phrase")?;
    let phrase = engine::generate_phrase();
    tty::phrase_screen(&phrase)?;
    engine::register(&ctx.paths, ctx.secrets(), &team, &phrase)?;
    let d = super::deliver(ctx, &team);
    // the registration is what the Hub must have before the phrase is any use
    let _ = crate::team::status::set_recovery_pending(
        &ctx.paths,
        &team,
        (!d.delivered()).then(|| ctx.now()),
    );
    let (card, member) = my_card(ctx, &team)?;
    let card = card_encode(&card);
    if json {
        let device = engine::derive(&team, &member, &phrase)?
            .public()
            .device_id();
        print_json(&d.json(new_json(&team, &member, &device, &card)))?;
    } else {
        println!("{}", render_new(&card));
    }
    Ok(0)
}

/// The card of this device's own member, from the local member list.
fn my_card(ctx: &Ctx, team: &TeamId) -> Result<(Card, MemberId)> {
    let db = ctx.roster(team)?;
    let me = ctx.identity(team)?.public().device_id();
    let member = roster::members(&db)?
        .into_iter()
        .find(|m| m.device == me)
        .ok_or_else(|| anyhow::anyhow!("this device is not in the member list"))?
        .member;
    let hub = roster::hub(&db)?;
    let card = Card {
        team: *team,
        member,
        hub: hub.address,
        hub_fp: hub.ssh_fp,
        genesis: bootstrap::genesis_hash(&db)?,
    };
    Ok((card, member))
}

fn run_replace(ctx: &Ctx, args: &[String], no_new_phrase: bool, json: bool) -> Result<i32> {
    let team = team_of(ctx, args, "replace the recovery phrase")?;
    let phrase = if no_new_phrase {
        None
    } else {
        new_gate(tty::is_tty()).map_err(refuse)?;
        let p = engine::generate_phrase();
        tty::phrase_screen(&p)?;
        Some(p)
    };
    engine::replace(&ctx.paths, ctx.secrets(), &team, phrase.as_deref())?;
    let d = super::deliver(ctx, &team);
    if json {
        print_json(&d.json(serde_json::json!({
            "recovery": if phrase.is_some() { "saved" } else { "none" },
        })))?;
    } else if phrase.is_some() {
        println!("The recovery phrase was replaced; the old one no longer works.");
    } else {
        println!("The recovery phrase was removed; the old one no longer works.");
    }
    Ok(0)
}

/// The reason of a failed `team recovery use` in plain words: the doubled `Can't recover:` goes, and
/// an ssh failure reads like the other Hub errors (`the Hub at <addr> refused the recovery key
/// (ssh said: ...)`), never `offline: ... | exit Some(255)`.
pub(crate) fn recover_reason(hub: &str, text: &str) -> String {
    let mut t = text.trim();
    while let Some(rest) = t.strip_prefix("Can't recover: ") {
        t = rest.trim();
    }
    if t.starts_with("offline: ") || t.starts_with("failed: ") {
        let why = crate::team::bootstrap::plain_transport(t);
        let why = why.trim_end_matches('.');
        return if why.contains("Permission denied") {
            format!("the Hub at {hub} refused the recovery key ({why})")
        } else {
            format!("the Hub at {hub} could not be reached ({why})")
        };
    }
    t.trim_end_matches('.').to_string()
}

/// Run `f`; when it fails on a machine that had no copy of the team before, take back the team
/// directory and the key entry it made, so a failed use never leaves a half-joined team.
pub(crate) fn leave_nothing_behind<T>(
    paths: &crate::profile::ProfilePaths,
    store: &dyn crate::credentials::PasswordStore,
    team: &TeamId,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let had_team = !domain::list(paths, team)?.is_empty();
    let out = f();
    if out.is_err() && !had_team {
        let _ = domain::forget(paths, store, team);
    }
    out
}

fn run_use(ctx: &Ctx, u: &UseArgs, json: bool) -> Result<i32> {
    use_gate(tty::is_tty(), free_memory_bytes()).map_err(refuse)?;
    let line = tty::read_line_noecho("Recovery phrase (six words):")?;
    let words = parse_phrase(&line).map_err(refuse)?;
    let fresh = if u.no_new_phrase {
        None
    } else {
        let p = engine::generate_phrase();
        tty::phrase_screen(&p)?;
        Some(p)
    };
    let c = &u.card;
    let fail = |e: anyhow::Error| {
        refuse(cant(
            "recover",
            &recover_reason(&c.hub, &format!("{e:#}")),
            &["Check the phrase and the card."],
        ))
    };
    // A failed use leaves nothing behind: a machine that had no copy of the team before gets its
    // directory and key entry taken back, whichever step failed.
    let saved = fresh.is_some();
    let r = match leave_nothing_behind(&ctx.paths, ctx.secrets(), &c.team, || {
        // A machine that has no copy of the team yet fetches and verifies the member list first.
        if domain::list(&ctx.paths, &c.team)?.is_empty() {
            attach_hub(ctx, c, &words)?;
        }
        use_phrase(ctx, c, &words, &u.cuts, fresh.clone())
    }) {
        Ok(r) => r,
        Err(e) => return Err(fail(e)),
    };
    if json {
        print_json(&use_json(
            &r.new_device,
            &u.cuts,
            saved,
            r.rejoin.as_deref(),
        ))?;
    } else {
        println!(
            "{}",
            render_use(&r.new_device, &u.cuts, saved, r.rejoin.as_deref(), &c.team)
        );
    }
    Ok(0)
}

// ---- calls into other lanes, one line each ----

/// Pin the Hub from the card and fetch the member list, verified from the
/// card's genesis, so `use_phrase_with` has a local team to work in.
fn attach_hub(ctx: &Ctx, c: &Card, words: &[String]) -> Result<()> {
    bootstrap::recovery_attach(
        &ctx.paths,
        ctx.secrets(),
        &c.team,
        &c.member,
        words,
        &c.hub,
        &c.hub_fp,
        &c.genesis,
    )
}

fn use_phrase(
    ctx: &Ctx,
    c: &Card,
    words: &[String],
    cuts: &[String],
    new_phrase: Option<Vec<String>>,
) -> Result<engine::RecoveryUse> {
    engine::use_phrase_with(
        &ctx.paths,
        ctx.secrets(),
        &c.team,
        &c.member,
        words,
        &engine::UseOpts {
            cut: cuts.to_vec(),
            new_phrase,
        },
    )
}
