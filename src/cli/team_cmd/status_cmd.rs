//! `sshub team status [--json] [--team T]` (plan 3.12): one verdict line,
//! then the details. Exit 0 for every verdict: the verdict is information.

use anyhow::Result;

use super::args::{self, Spec};
use super::ctx::Ctx;
use super::{print_json, tty};
use crate::cli::context::dim;
use crate::team::status::{self, TeamStatusTeam};
use crate::team::words::{age, ago, fmt_time};

const SPEC: Spec = Spec {
    switches: &[],
    values: &[],
};

const USAGE: &str = "sshub team status [--json] [--team <id|name>]";

pub fn run(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = args::parse(args, &SPEC)?;
    p.exactly(0, USAGE)?;
    let team = ctx.team(&p, "show the team status")?;
    if !ctx.joined(&ctx.roster(&team)?) {
        return Err(ctx.not_joined(&team, "show the team status"));
    }
    let (st, line) = status::collect_with_line(&ctx.paths, &team)?;
    if p.json() {
        print_json(&st)?;
        return Ok(0);
    }
    println!("{line}");
    if let Some(t) = &st.team {
        for n in &t.notices {
            println!("{n}");
        }
        let tty = tty::is_tty();
        for l in details(t, ctx.now()) {
            match l {
                Line::Plain(s) => println!("{s}"),
                Line::Dim(s) => println!("{}", dim(&s, tty)),
            }
        }
    }
    Ok(0)
}

enum Line {
    Plain(String),
    Dim(String),
}

/// The lines under the verdict, in the order a member reads them.
fn details(t: &TeamStatusTeam, now: i64) -> Vec<Line> {
    let mut out = vec![Line::Plain(format!("{} (you are {})", t.name, t.role))];
    for s in &t.spaces {
        let mut l = format!(
            "  Space {}: {} {}, ",
            s.name,
            s.hosts,
            if s.hosts == 1 { "server" } else { "servers" }
        );
        match s.synced {
            Some(at) => l.push_str(&format!("synced {}", fmt_time(at))),
            None => l.push_str("not synced yet"),
        }
        if s.held > 0 {
            l.push_str(&format!(", {} waiting for review", s.held));
        }
        out.push(Line::Plain(l));
    }
    for d in &t.devices {
        let recovery = if d.recovery { " (recovery)" } else { "" };
        out.push(Line::Plain(format!(
            "  Device {} of {}{recovery}",
            d.name, d.member
        )));
    }
    if let Some(at) = t.last_admin_report {
        out.push(Line::Dim(format!(
            "Last reported by an admin {}",
            ago(now - at)
        )));
    }
    out.extend(t.admin_lines.iter().cloned().map(Line::Dim));
    for r in &t.receipts {
        let short = &r.removal[..r.removal.len().min(8)];
        let mut l = format!(
            "Removal {short}: reported by {} of {} devices",
            r.reported, r.total
        );
        if !r.missing.is_empty() {
            let names: Vec<String> = r
                .missing
                .iter()
                .map(|m| format!("{} ({})", m.name, age(m.age)))
                .collect();
            l.push_str(&format!("; not yet: {}", names.join(", ")));
        }
        out.push(Line::Dim(l));
    }
    if t.rollback.is_some() {
        out.push(Line::Dim(
            "Your Hub went back to an earlier state; nothing is lost, your changes are being re-sent"
                .to_string(),
        ));
    }
    out
}
