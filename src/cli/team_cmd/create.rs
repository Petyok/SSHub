//! `sshub team create <name> --hub <host:port> --claim <string> [--preset ..]
//! [--no-recovery]` (plan 3.12, 3.14 items 1 and 5.1, 3.15 2a).

use anyhow::Result;
use sshub_sync_proto::team::{Preset, ShareId, TeamId};

use super::args::{self, Spec};
use super::ctx::Ctx;
use super::{print_json, refuse, tty, Refusal, Usage};
use crate::team::words::cant;
use crate::team::{bootstrap, recovery as engine};

const SPEC: Spec = Spec {
    switches: &["no-recovery"],
    values: &["hub", "claim", "preset"],
};

const USAGE: &str = "usage: sshub team create <name> --hub <host:port> --claim <string> [--preset solo|small|company] [--no-recovery]";

/// Printed once on stderr when no phrase was saved (3.14 item 1).
pub(crate) const NO_PHRASE_WARNING: &str = "No recovery phrase was saved. If this computer is lost nobody can add or remove members until you make a new team. Run sshub team recovery new on a terminal to save one.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreateArgs {
    pub name: String,
    pub hub: String,
    pub claim: String,
    pub preset: Preset,
    pub no_recovery: bool,
}

pub(crate) fn parse(args: &[String]) -> Result<CreateArgs, Usage> {
    let p = args::parse(args, &SPEC)?;
    let name = p.exactly(1, USAGE.trim_start_matches("usage: "))?[0].clone();
    let need = |f: &str| {
        p.value(f)
            .map(str::to_string)
            .ok_or_else(|| Usage(format!("{USAGE}\n(missing --{f})")))
    };
    let preset = match p.value("preset") {
        None => Preset::Small,
        Some(s) => Preset::parse(s)
            .ok_or_else(|| Usage("--preset is one of solo, small, company".to_string()))?,
    };
    Ok(CreateArgs {
        name,
        hub: need("hub")?,
        claim: need("claim")?,
        preset,
        no_recovery: p.switch("no-recovery"),
    })
}

/// Checked before the Hub is contacted.
pub(crate) fn name_refusal(name: &str) -> Option<String> {
    (name.contains('/') || name.contains('@')).then(|| {
        cant(
            "create the team",
            "names cannot contain / or @",
            &["Pick another name.", "Run sshub team create <name> again."],
        )
    })
}

pub(crate) fn bad_claim() -> String {
    cant(
        "create the team",
        "the claim string is not valid for this Hub",
        &[
            "Whoever runs the Hub can print a new one.",
            "Run sshub team-hub init on the Hub.",
        ],
    )
}

/// The refusal text for an error of `team_create`: the families of 5.1 get
/// their fixed reason and a tail; anything else keeps the reason it came with.
pub(crate) fn create_refusal(error_text: &str) -> String {
    let t = error_text.trim();
    let reason = t
        .strip_prefix("Can't create the team: ")
        .unwrap_or(t)
        .trim_end_matches('.');
    // The Hub's own text, ssh reason included, decides these two first: the ssh reason is free text.
    if reason.starts_with("the Hub at ") && reason.contains("refused the claim's key (") {
        return cant(
            "create the team",
            reason,
            &[
                "A refused key can also mean the claim was already used.",
                "Whoever runs the Hub can print a new one with sshub team-hub init.",
            ],
        );
    }
    if reason.starts_with("the Hub at ") && reason.contains("could not be reached (") {
        return cant(
            "create the team",
            reason,
            &["Check the address and the network.", "Nothing was changed."],
        );
    }
    if reason.contains("already has a team") || reason.contains("already set up") {
        cant(
            "create the team",
            "this Hub already has a team",
            &[
                "Ask whoever runs the Hub for an invite, or use another Hub.",
                "Run sshub team join <link> to join it.",
            ],
        )
    } else if reason.contains("not valid for this Hub") {
        bad_claim()
    } else if reason.contains("names cannot contain") {
        cant(
            "create the team",
            "names cannot contain / or @",
            &["Pick another name.", "Run sshub team create <name> again."],
        )
    } else {
        cant("create the team", reason, &["Nothing was changed."])
    }
}

pub(crate) fn created_text(name: &str) -> String {
    format!("Created {name} with the space \"main\".\nInvite someone: sshub team invite <label>")
}

pub(crate) fn create_json(
    team: &TeamId,
    space: &ShareId,
    name: &str,
    recovery: &str,
) -> serde_json::Value {
    serde_json::json!({
        "team": team.hex(),
        "space": space.hex(),
        "name": name,
        // "saved" (on the Hub), "pending" (saved here, not on the Hub yet) or "skipped"
        "recovery": recovery,
    })
}

/// Offer the phrase only on a terminal and without `--no-recovery`.
pub(crate) fn offers_phrase(tty: bool, no_recovery: bool) -> bool {
    tty && !no_recovery
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let a = parse(args)?;
    let json = args.iter().any(|x| x == "--json");
    if let Some(text) = name_refusal(&a.name) {
        return Err(refuse(text));
    }
    let claim = bootstrap::claim_parse(&a.claim).map_err(|_| refuse(bad_claim()))?;
    if claim.hub != a.hub {
        return Err(refuse(bad_claim()));
    }
    let (team, space) =
        bootstrap::team_create(&ctx.paths, ctx.secrets(), &a.name, &claim, a.preset)
            .map_err(|e| refuse(create_refusal(&format!("{e:#}"))))?;
    if !json {
        println!("{}", created_text(&a.name));
    }
    let recovery = if offers_phrase(tty::is_tty(), a.no_recovery) {
        match offer_phrase(ctx, &team) {
            Ok(true) => "saved",
            Ok(false) => {
                // The team exists and the phrase is saved here; only the Hub has not got it yet.
                eprintln!("{}", crate::team::status::recovery_pending_text(&team));
                "pending"
            }
            Err(e) => {
                // The team exists and stays; only the phrase was not saved.
                let text = match e.downcast_ref::<Refusal>() {
                    Some(r) => r.0.clone(),
                    None => cant(
                        "save a recovery phrase",
                        &format!("{e:#}"),
                        &["Nothing was saved."],
                    ),
                };
                eprintln!("{text}");
                eprintln!(
                    "The team was created and nothing else changed. Run sshub team recovery new to try again."
                );
                if json {
                    print_json(&create_json(&team, &space, &a.name, "skipped"))?;
                }
                return Ok(1);
            }
        }
    } else {
        eprintln!("{NO_PHRASE_WARNING}");
        "skipped"
    };
    if json {
        print_json(&create_json(&team, &space, &a.name, recovery))?;
    }
    Ok(0)
}

/// The screen of 3.15 2a, then the registration; the phrase leaves this
/// function only into the register call. `Ok(true)`: the Hub has the registration (a round
/// followed it); `Ok(false)`: saved here only, and `team status` says so until a round pushes it.
fn offer_phrase(ctx: &Ctx, team: &TeamId) -> Result<bool> {
    let phrase = engine::generate_phrase();
    tty::phrase_screen(&phrase)?;
    engine::register(&ctx.paths, ctx.secrets(), team, &phrase)?;
    Ok(register_delivered(ctx, team))
}

/// Push a registration just made, and remember whether it reached the Hub. The failure line is
/// the caller's (it has its own words); nothing is printed here.
pub(crate) fn register_delivered(ctx: &Ctx, team: &TeamId) -> bool {
    let d = super::delivery_of(&crate::team::client::round(&ctx.paths, team));
    let at = if d.delivered() { None } else { Some(ctx.now()) };
    let _ = crate::team::status::set_recovery_pending(&ctx.paths, team, at);
    d.delivered()
}
