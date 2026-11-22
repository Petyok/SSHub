//! `team export-roster` and `team hub-rekey`.

use anyhow::Result;
use serde::Serialize;
use sshub_sync_proto::team::DomainId;

use crate::sync::protocol::WireOp;
use crate::sync::wire::SignedOpBytes;
use crate::team::words::cant;
use crate::team::{bootstrap, publish};

use super::args::{parse, Spec};
use super::ctx::Ctx;
use super::{print_json, refuse, Usage};

pub fn run(ctx: &Ctx, verb: &str, args: &[String]) -> Result<i32> {
    match verb {
        "export-roster" => export_roster(ctx, args),
        "hub-rekey" => hub_rekey(ctx, args),
        other => Err(Usage(format!("unknown command {other}")).into()),
    }
}

/// One JSON line per signed op, in the wire form (`canonical` base64, `sig` hex).
pub fn roster_lines(ops: &[SignedOpBytes]) -> Result<Vec<String>> {
    ops.iter()
        .map(|(canonical, sig)| {
            Ok(serde_json::to_string(&WireOp {
                canonical: canonical.clone(),
                sig: *sig,
            })?)
        })
        .collect()
}

fn export_roster(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = parse(args, &Spec::default())?;
    p.exactly(0, "team export-roster [--json]")?;
    let team = ctx.team(&p, "export the member list")?;
    let lines = roster_lines(&bootstrap::export_roster(&ctx.paths, &team)?)?;
    if p.json() {
        print_json(&lines)?;
    } else {
        for l in &lines {
            println!("{l}");
        }
    }
    Ok(0)
}

#[derive(Serialize, Debug, PartialEq)]
pub struct RekeyDomain {
    pub domain: String,
    pub done: bool,
}

#[derive(Debug, PartialEq)]
pub struct RekeyOutcome {
    pub domains: Vec<RekeyDomain>,
    pub done: usize,
    /// The refusal text when any part failed.
    pub failure: Option<String>,
}

#[cfg(test)]
impl RekeyOutcome {
    pub fn exit_code(&self) -> i32 {
        i32::from(self.failure.is_some())
    }
}

pub fn rekey_outcome(results: &[(DomainId, bool)]) -> RekeyOutcome {
    let done = results.iter().filter(|(_, ok)| *ok).count();
    let failed = results.len() - done;
    RekeyOutcome {
        domains: results
            .iter()
            .map(|(d, ok)| RekeyDomain {
                domain: d.hex(),
                done: *ok,
            })
            .collect(),
        done,
        failure: (failed > 0).then(|| {
            cant(
                "finish moving to the new Hub",
                &format!("{failed} of {} parts failed", results.len()),
                &[
                    "Run the same command again, it resumes.",
                    "sshub team hub-rekey --claim <string>.",
                ],
            )
        }),
    }
}

fn hub_rekey(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &[],
        values: &["claim"],
    };
    let p = parse(args, &spec)?;
    p.exactly(0, "team hub-rekey --claim <string>")?;
    let claim_arg = p
        .value("claim")
        .ok_or_else(|| Usage("team hub-rekey --claim <string>".into()))?;
    let team = ctx.team(&p, "move to a new Hub")?;
    let claim = bootstrap::claim_parse(claim_arg).map_err(|e| {
        refuse(cant(
            "move to a new Hub",
            &format!("the claim string is not valid: {e:#}"),
            &[
                "Ask the new Hub's operator for it.",
                "sshub team hub-rekey --claim <string>.",
            ],
        ))
    })?;
    let results = publish::rekey_all(&ctx.paths, ctx.secrets(), &team, &claim)?;
    let out = rekey_outcome(&results);
    if p.json() {
        print_json(&serde_json::json!({ "domains": out.domains }))?;
    } else {
        println!("{} of {} done", out.done, out.domains.len());
    }
    match out.failure {
        Some(text) => Err(refuse(text)),
        None => Ok(0),
    }
}
