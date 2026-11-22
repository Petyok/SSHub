//! `team policy [--min-format N] [--check] [--json]`.

use anyhow::Result;
use serde::Serialize;
use sshub_sync_proto::oplog::OpBody;
use sshub_sync_proto::team::{Preset, TeamOp};

use crate::team::client;
use crate::team::roster::{self, MemberRow};
use crate::team::words::cant;

use super::args::{parse, Spec};
use super::ctx::Ctx;
use super::members::{is_admin, signer};
use super::{print_json, refuse, Usage};

#[derive(Serialize, Debug, PartialEq)]
pub struct PolicyJson {
    pub name: String,
    pub preset: &'static str,
    pub k: u8,
    pub k_eff: u8,
    pub min_format: u16,
    /// The owner's member NAME.
    pub owner: String,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct BehindJson {
    pub device: String,
    pub name: String,
    pub format: u16,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct CheckJson {
    pub min_format: u16,
    pub behind: Vec<BehindJson>,
}

pub fn preset_name(p: Preset) -> &'static str {
    match p {
        Preset::Solo => "solo",
        Preset::Small => "small",
        Preset::Company => "company",
    }
}

pub fn policy_text(p: &PolicyJson) -> String {
    format!(
        "{}: preset {}, minimum version {}\nAdmin signatures needed: {} (now {})\nOwner: {}\n",
        p.name, p.preset, p.min_format, p.k, p.k_eff, p.owner
    )
}

/// Devices whose last spoken format is below `n`, by device id; `formats` is
/// `(device, format)`.
pub fn behind(
    n: u16,
    formats: &[(String, u16)],
    name_of: impl Fn(&str) -> String,
) -> Vec<BehindJson> {
    let mut out: Vec<BehindJson> = formats
        .iter()
        .filter(|(_, f)| *f < n)
        .map(|(d, f)| BehindJson {
            device: d.clone(),
            name: name_of(d),
            format: *f,
        })
        .collect();
    out.sort_by(|a, b| a.device.cmp(&b.device));
    out
}

/// `Some(refusal)` when `n` is newer than this build.
pub fn min_format_refusal(n: u16) -> Option<String> {
    (n > crate::team::team_format()).then(|| {
        cant(
            "raise the minimum version",
            &format!(
                "{n} is newer than this sshub supports ({})",
                crate::team::team_format()
            ),
            &["It needs a newer sshub."],
        )
    })
}

pub fn not_admin_text(action: &str, command: &str) -> String {
    cant(action, "you are not an admin", &["Ask an admin.", command])
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<i32> {
    const USAGE: &str = "team policy [--min-format N [--check]] [--json]";
    let spec = Spec {
        switches: &["check"],
        values: &["min-format"],
    };
    let p = parse(args, &spec)?;
    p.exactly(0, USAGE)?;
    let n = match p.value("min-format") {
        Some(s) => Some(
            s.parse::<u16>()
                .map_err(|_| Usage(format!("{s} is not a version number")))?,
        ),
        None => None,
    };
    if p.switch("check") && n.is_none() {
        return Err(Usage("--check needs --min-format N".into()).into());
    }
    let team = ctx.team(&p, "read the team policy")?;
    let roster = ctx.roster(&team)?;
    let rows = roster::members(&roster)?;

    let Some(n) = n else {
        let pol = roster::policy(&roster)?;
        let owner = rows
            .iter()
            .find(|r| r.member == pol.owner)
            .map_or_else(|| pol.owner.hex(), |r| r.member_name.clone());
        let out = PolicyJson {
            name: pol.name,
            preset: preset_name(pol.preset),
            k: pol.k,
            k_eff: pol.k_eff,
            min_format: pol.min_format,
            owner,
        };
        if p.json() {
            print_json(&out)?;
        } else {
            print!("{}", policy_text(&out));
        }
        return Ok(0);
    };

    let me = signer(ctx, &team, &roster)?;
    if p.switch("check") {
        if !is_admin(me.role) {
            return Err(refuse(not_admin_text(
                "check the minimum version",
                "sshub team policy --min-format N --check.",
            )));
        }
        let formats: Vec<(String, u16)> = client::policy_formats(&ctx.paths, &team)?
            .into_iter()
            .map(|f| (f.device, f.format))
            .collect();
        let out = CheckJson {
            min_format: n,
            behind: behind(n, &formats, |d| device_name(&rows, d)),
        };
        if p.json() {
            print_json(&out)?;
        } else if out.behind.is_empty() {
            println!("Every device is on version {n} or newer");
        } else {
            println!(
                "{} devices have not synced version {n} yet:",
                out.behind.len()
            );
            for b in &out.behind {
                println!("  {} ({}) is on version {}", b.name, b.device, b.format);
            }
        }
        return Ok(0);
    }

    if let Some(text) = min_format_refusal(n) {
        return Err(refuse(text));
    }
    if !is_admin(me.role) {
        return Err(refuse(not_admin_text(
            "raise the minimum version",
            "sshub team policy.",
        )));
    }
    let basis = roster::basis_of(&roster, &me.device)?;
    roster::append(
        &roster,
        &me.identity,
        OpBody::Team(TeamOp::TeamPolicySet {
            min_format: Some(n),
            admin_cosign_k: None,
            basis,
        }),
    )?;
    let d = super::deliver(ctx, &team);
    if p.json() {
        print_json(&d.json(serde_json::json!({ "min_format": n })))?;
    } else {
        println!("Minimum version is now {n}");
    }
    Ok(0)
}

/// The device's own name; the id itself when unknown.
fn device_name(rows: &[MemberRow], device: &str) -> String {
    rows.iter()
        .find(|r| r.device == device)
        .map_or_else(|| device.to_string(), |r| r.name.clone())
}
