//! `team space create|copy`, `team publish`, `team unpublish`, `team review`.

use anyhow::Result;
use serde::Serialize;
use sshub_sync_proto::team::{CredsMode, DomainId, ShareId, TeamId};
use sshub_sync_proto::uid::{uid_hex, Uid};

use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::team::publish::{self, PublishOpts};
use crate::team::view::{self, NameResolution};
use crate::team::words::cant;
use crate::team::{domain, review, roster};

use super::args::{parse, Parsed, Spec};
use super::ctx::Ctx;
use super::members::{is_admin, signer};
use super::{print_json, refuse, tty, Usage};

/// Printed when passwords are asked for: Stage 1 spaces hold hosts only.
pub const PASSWORDS_NOTICE: &str =
    "Saved passwords for a space need a later sshub; the space is hosts only";

pub fn run(ctx: &Ctx, verb: &str, args: &[String]) -> Result<i32> {
    match verb {
        "space" => match args.split_first() {
            Some((sub, rest)) if sub == "create" => space_create(ctx, rest),
            Some((sub, rest)) if sub == "copy" => space_copy(ctx, rest),
            Some((sub, rest)) if sub == "add-device" => space_add_device(ctx, rest),
            _ => Err(Usage(
                "team space create <name> | copy <name> --from <space> | add-device <device>"
                    .into(),
            )
            .into()),
        },
        "publish" => publish_cmd(ctx, args),
        "unpublish" => unpublish(ctx, args),
        "review" => review_cmd(ctx, args),
        other => Err(Usage(format!("unknown command {other}")).into()),
    }
}

/// The spaces this device may see by name (space isolation).
fn visible(ctx: &Ctx, team: &TeamId, roster: &LauncherStore) -> Result<Vec<roster::SpaceRow>> {
    let me = ctx.identity(team)?.public().device_id();
    crate::team::view::visible_spaces(&ctx.paths, team, roster, &me)
}

/// The space a verb acts on: `--space`, else the only space of the team.
fn pick_space(
    ctx: &Ctx,
    team: &TeamId,
    p: &Parsed,
    roster: &LauncherStore,
    action: &str,
) -> Result<ShareId> {
    if let Some(sel) = p.value("space") {
        return ctx.space(team, roster, sel, action);
    }
    match visible(ctx, team, roster)?.as_slice() {
        [one] => Ok(one.share),
        _ => Err(refuse(cant(
            action,
            "the team has more than one space",
            &["Add --space <name>."],
        ))),
    }
}

// ----------------------------------------------------------------- space

/// The refusals of `team space create|copy`, in order.
pub fn space_name_refusal(name: &str, existing: &[String], admin: bool) -> Option<String> {
    let action = format!("create the space \"{name}\"");
    let cmd = "sshub team space create <name>.";
    if !admin {
        return Some(cant(
            &action,
            "only admins can create spaces",
            &["Ask an admin.", cmd],
        ));
    }
    if name.contains('/') || name.contains('@') {
        return Some(cant(
            &action,
            "names cannot contain / or @",
            &["Pick another name.", cmd],
        ));
    }
    if existing.iter().any(|e| e == name) {
        return Some(cant(
            &action,
            &format!("a space named {name} already exists"),
            &["Pick another name.", cmd],
        ));
    }
    None
}

/// The notice for a yes to the passwords question; the space is still made.
pub fn passwords_notice(yes: bool) -> Option<&'static str> {
    yes.then_some(PASSWORDS_NOTICE)
}

fn ask_yes_no(question: &str) -> bool {
    tty::read_line(&format!("{question} [y/N]"))
        .is_ok_and(|l| matches!(l.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// `Added <name> to <n> spaces.` or `Nothing to add.`
pub fn add_device_text(name: &str, spaces: usize) -> String {
    match spaces {
        0 => "Nothing to add.".to_string(),
        1 => format!("Added {name} to 1 space."),
        n => format!("Added {name} to {n} spaces."),
    }
}

/// `team space add-device <device> [--team T] [--json]`: an admin puts a device that is in the member
/// list but in no space yet (one a recovery added) into the spaces its member is in.
fn space_add_device(ctx: &Ctx, args: &[String]) -> Result<i32> {
    const ACTION: &str = "add a device to the spaces";
    let p = parse(args, &Spec::default())?;
    let [dev] = p.exactly(1, "team space add-device <device>")? else {
        unreachable!("exactly(1) returns one");
    };
    let device = DomainId::parse(dev)
        .map_err(|e| Usage(format!("<device>: {e}")))?
        .hex();
    let team = ctx.team(&p, ACTION)?;
    let roster = ctx.roster(&team)?;
    let me = signer(ctx, &team, &roster)?;
    if !is_admin(me.role) {
        return Err(refuse(super::policy::not_admin_text(
            ACTION,
            &format!("sshub team space add-device {device}."),
        )));
    }
    let name = roster::members(&roster)?
        .into_iter()
        .find(|m| m.device == device)
        .map_or_else(|| device.clone(), |m| m.member_name);
    let ops = roster::space_device_add(&ctx.paths, ctx.secrets(), &team, &device)
        .map_err(|e| refuse(cant(ACTION, &format!("{e:#}"), &["Nothing was changed."])))?;
    // The new rows only count once the Hub has them: one round over the roster and the spaces.
    let d = if ops.is_empty() {
        super::Delivery::default()
    } else {
        super::deliver(ctx, &team)
    };
    if p.json() {
        let hashes: Vec<String> = ops.iter().map(|o| hex::encode(o.hash())).collect();
        print_json(&d.json(serde_json::json!({ "ops": hashes })))?;
    } else {
        println!("{}", add_device_text(&name, ops.len()));
    }
    Ok(0)
}

fn space_create(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = parse(args, &Spec::default())?;
    let [name] = p.exactly(1, "team space create <name>")? else {
        unreachable!("exactly(1) returns one");
    };
    let team = ctx.team(&p, "create a space")?;
    let roster = ctx.roster(&team)?;
    let me = signer(ctx, &team, &roster)?;
    let existing: Vec<String> = roster::spaces(&roster)?
        .into_iter()
        .map(|s| s.name)
        .collect();
    if let Some(text) = space_name_refusal(name, &existing, is_admin(me.role)) {
        return Err(refuse(text));
    }
    if tty::is_tty() {
        if let Some(n) = passwords_notice(ask_yes_no("Save passwords for this space too?")) {
            eprintln!("{n}");
        }
    }
    let share = roster::space_create(&ctx.paths, ctx.secrets(), &team, name, CredsMode::None)?;
    created(&p, name, &share, &super::deliver(ctx, &team))
}

fn space_copy(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &[],
        values: &["from"],
    };
    let p = parse(args, &spec)?;
    let [name] = p.exactly(1, "team space copy <name> --from <space>")? else {
        unreachable!("exactly(1) returns one");
    };
    let from = p
        .value("from")
        .ok_or_else(|| Usage("team space copy <name> --from <space>".into()))?;
    let action = "copy a space";
    let team = ctx.team(&p, action)?;
    let roster = ctx.roster(&team)?;
    let me = signer(ctx, &team, &roster)?;
    let existing: Vec<String> = roster::spaces(&roster)?
        .into_iter()
        .map(|s| s.name)
        .collect();
    if let Some(text) = space_name_refusal(name, &existing, is_admin(me.role)) {
        return Err(refuse(text));
    }
    let source = ctx.space(&team, &roster, from, action)?;
    let share = publish::space_copy(&ctx.paths, ctx.secrets(), &team, &source, name)?;
    created(&p, name, &share, &super::deliver(ctx, &team))
}

fn created(p: &Parsed, name: &str, share: &ShareId, d: &super::Delivery) -> Result<i32> {
    if p.json() {
        print_json(&d.json(serde_json::json!({ "space": share.hex() })))?;
    } else {
        println!("Created the space \"{name}\"");
    }
    Ok(0)
}

// --------------------------------------------------------------- publish

#[derive(Serialize, Debug, PartialEq)]
pub struct PublishedJson {
    pub host: String,
    pub uid: String,
    pub pin: Option<String>,
}

pub fn published_json(items: &[(String, Uid, Option<[u8; 32]>)]) -> serde_json::Value {
    let rows: Vec<PublishedJson> = items
        .iter()
        .map(|(host, uid, pin)| PublishedJson {
            host: host.clone(),
            uid: uid_hex(uid),
            pin: pin.map(hex::encode),
        })
        .collect();
    serde_json::json!({ "published": rows })
}

/// What the person reads for one published host.
pub fn publish_lines(
    host: &str,
    space: &str,
    pin: Option<&[u8; 32]>,
    remove_mine: bool,
    changed: bool,
) -> Vec<String> {
    if !changed {
        return vec!["Nothing to update".to_string()];
    }
    let mut out = vec![format!("Published {host} to {space}")];
    match pin {
        Some(pin) => out.push(format!(
            "Host key fingerprint {}",
            crate::team::connect::fingerprint(pin)
        )),
        None => out.push("This server offers no Ed25519 key, so it cannot be pinned".to_string()),
    }
    out.push(if remove_mine {
        format!("Your own copy of {host} was removed")
    } else {
        format!("Your own copy of {host} is kept, also shared in {space}")
    });
    out
}

fn publish_cmd(ctx: &Ctx, args: &[String]) -> Result<i32> {
    const USAGE: &str = "team publish <host>... [--space S] [--remove-mine] [--new]";
    let spec = Spec {
        switches: &["remove-mine", "new"],
        values: &["space"],
    };
    let p = parse(args, &spec)?;
    if p.pos.is_empty() {
        return Err(Usage(USAGE.into()).into());
    }
    let team = ctx.team(&p, "publish a host")?;
    let roster = ctx.roster(&team)?;
    let share = pick_space(ctx, &team, &p, &roster, "publish a host")?;
    let space_name = roster::spaces(&roster)?
        .into_iter()
        .find(|s| s.share == share)
        .map_or_else(|| share.hex(), |s| s.name);
    let personal = LauncherStore::open(ctx.paths.launcher_db())?;
    // resolve every name first so a typo publishes nothing
    let mut hosts = Vec::new();
    for name in &p.pos {
        let host = personal.get_host_by_name(name)?.ok_or_else(|| {
            refuse(cant(
                &format!("publish {name}"),
                &format!("there is no server called {name} on this computer"),
                &["Check the name.", "sshub host list."],
            ))
        })?;
        hosts.push(host);
    }
    let mut done = Vec::new();
    let mut changed = false;
    for host in &hosts {
        let out = publish::publish(
            &ctx.paths,
            ctx.secrets(),
            &team,
            &share,
            host,
            PublishOpts {
                remove_mine: p.switch("remove-mine"),
                new: p.switch("new"),
            },
        )?;
        if !p.json() {
            for line in publish_lines(
                &host.name,
                &space_name,
                out.pin.as_ref(),
                p.switch("remove-mine"),
                !out.unchanged,
            ) {
                println!("{line}");
            }
        }
        changed |= !out.unchanged;
        done.push((out.host, out.uid, out.pin));
    }
    // What was published only counts once the Hub has it: one round, through the shared helper.
    let d = if changed {
        super::deliver(ctx, &team)
    } else {
        super::Delivery::default()
    };
    if p.json() {
        print_json(&d.json(published_json(&done)))?;
    }
    Ok(0)
}

// ------------------------------------------------------------- unpublish

#[derive(Debug, PartialEq)]
pub enum UnpublishStep {
    Nothing,
    Delete(Uid),
}

pub const NOTHING_TO_REMOVE: &str = "Nothing to remove";

pub fn unpublish_step(mapped: Option<Uid>) -> UnpublishStep {
    mapped.map_or(UnpublishStep::Nothing, UnpublishStep::Delete)
}

fn unpublish(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &[],
        values: &["space"],
    };
    let p = parse(args, &spec)?;
    let [host] = p.exactly(1, "team unpublish <host> [--space S]")? else {
        unreachable!("exactly(1) returns one");
    };
    let action = format!("unpublish {host}");
    let team = ctx.team(&p, &action)?;
    let roster = ctx.roster(&team)?;
    let share = if host.contains('/') {
        let personal = LauncherStore::open(ctx.paths.launcher_db())?;
        let names: Vec<String> = personal.list_hosts()?.into_iter().map(|h| h.name).collect();
        match view::resolve_name(&ctx.paths, &names, host, tty::is_tty()) {
            NameResolution::Shared(h) if h.team == team => h.share,
            NameResolution::Ambiguous(_) => {
                return Err(refuse(cant(
                    &action,
                    &format!("{host} is ambiguous"),
                    &[
                        "Use the space name and the host name.",
                        "sshub team unpublish <space>/<name>.",
                    ],
                )))
            }
            _ => pick_space(ctx, &team, &p, &roster, &action)?,
        }
    } else {
        pick_space(ctx, &team, &p, &roster, &action)?
    };
    // `None`: this computer never published that name to the space.
    let removed = publish::unpublish_by_name(&ctx.paths, ctx.secrets(), &team, &share, host)?;
    match unpublish_step(removed) {
        UnpublishStep::Nothing => {
            if p.json() {
                print_json(&serde_json::json!({ "removed": [] }))?;
            } else {
                println!("{NOTHING_TO_REMOVE}");
            }
        }
        UnpublishStep::Delete(uid) => {
            if p.json() {
                print_json(&serde_json::json!({ "removed": [uid_hex(&uid)] }))?;
            } else {
                println!("Removed {host} from the space");
            }
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------- review

#[derive(Serialize, Debug, PartialEq)]
pub struct ReviewJson {
    pub group: String,
    pub summary: String,
    pub count: u32,
    pub author: String,
    pub paged: bool,
}

pub fn review_line(g: &ReviewJson) -> String {
    format!(
        "{}  {} changes by {}: {}",
        g.group, g.count, g.author, g.summary
    )
}

/// `(approve, group id)` of the one action asked for, `None` for a listing.
/// Both flags, or a missing or "all" id, are refused: no approve-all.
pub fn review_target(
    approve: Option<&str>,
    reject: Option<&str>,
) -> Result<Option<(bool, String)>, String> {
    let (is_approve, id) = match (approve, reject) {
        (None, None) => return Ok(None),
        (Some(a), None) => (true, a),
        (None, Some(r)) => (false, r),
        (Some(_), Some(_)) => {
            return Err(cant(
                "review changes",
                "approve and reject cannot be combined",
                &["Do one at a time.", "sshub team review."],
            ))
        }
    };
    if id.is_empty() || id == "all" {
        return Err(cant(
            if is_approve {
                "approve changes"
            } else {
                "reject changes"
            },
            "name the group; there is no approve-all",
            &["Look at each group first.", "sshub team review."],
        ));
    }
    Ok(Some((is_approve, id.to_string())))
}

fn review_cmd(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &[],
        values: &["approve", "reject", "space"],
    };
    let p = parse(args, &spec)?;
    p.exactly(
        0,
        "team review [--approve <group> | --reject <group>] [--space S]",
    )?;
    let target = review_target(p.value("approve"), p.value("reject")).map_err(refuse)?;
    let team = ctx.team(&p, "review changes")?;
    let roster = ctx.roster(&team)?;
    let shares: Vec<ShareId> = match p.value("space") {
        Some(sel) => vec![ctx.space(&team, &roster, sel, "review changes")?],
        None => visible(ctx, &team, &roster)?
            .into_iter()
            .map(|s| s.share)
            .collect(),
    };
    // A space nobody has synced has no database file; never make one.
    let present = domain::list(&ctx.paths, &team)?;
    // (space, listed group, the group's own id inside that space)
    let mut found: Vec<(ShareId, ReviewJson, String)> = Vec::new();
    for share in &shares {
        if !present
            .iter()
            .any(|(id, kind)| id == share && *kind == DomainKind::Share)
        {
            continue;
        }
        let db = domain::open(&ctx.paths, &team, share, DomainKind::Share)?;
        for g in review::groups(&db)? {
            // a group id is unique inside one space only: the listing names the space too
            found.push((
                *share,
                ReviewJson {
                    group: format!("{}:{}", share.hex(), g.id),
                    summary: g.summary,
                    count: u32::try_from(g.ops.len()).unwrap_or(u32::MAX),
                    author: g.author,
                    paged: g.paged,
                },
                g.id,
            ));
        }
    }
    let Some((approve, id)) = target else {
        if p.json() {
            let rows: Vec<&ReviewJson> = found.iter().map(|(_, g, _)| g).collect();
            print_json(&rows)?;
        } else if found.is_empty() {
            println!("Nothing is waiting for review");
        } else {
            for (_, g, _) in &found {
                println!("{}", review_line(g));
            }
        }
        return Ok(0);
    };
    let action = if approve {
        "approve changes"
    } else {
        "reject changes"
    };
    let Some((share, _, own)) = found.iter().find(|(_, g, _)| g.group == id) else {
        return Err(refuse(cant(
            action,
            &format!("there is no waiting group {id}"),
            &["Check the id.", "sshub team review."],
        )));
    };
    let db = domain::open(&ctx.paths, &team, share, DomainKind::Share)?;
    let n = if approve {
        review::approve_group(&db, own)?
    } else {
        review::reject_group(&db, own)?
    };
    if p.json() {
        print_json(&serde_json::json!({ "group": id, "count": n, "approved": approve }))?;
    } else {
        println!(
            "{} {n} changes in {id}",
            if approve { "Approved" } else { "Rejected" }
        );
    }
    Ok(0)
}
