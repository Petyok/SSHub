//! `team list | members | role | remove | leave | forget | owner-transfer`.
//!
//! The refusals, the stale-view check, the removal screen and the JSON rows
//! are plain functions so tests need no Hub and no keyring.

use anyhow::Result;
use serde::Serialize;
use sshub_sync_proto::team::{MemberId, Role, TeamId};

use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::team::roster::{self, MemberRow, MemberState, RemoveOpts};
use crate::team::words::{cant, parse_role, role_name, role_phrase};
use crate::team::{client, domain, owner, seen};

use super::args::{parse, Spec};
use super::ctx::Ctx;
use super::{deliver, print_json, refuse, tty, Usage};

/// A view of the team refreshed within this many seconds needs no
/// `--confirm-stale`.
const FRESH_SECS: i64 = 300;
/// `view_is_stale` answer when no round was ever completed.
pub const NEVER: i64 = -1;

pub fn run(ctx: &Ctx, verb: &str, args: &[String]) -> Result<i32> {
    match verb {
        "list" => list(ctx, args),
        "members" => members(ctx, args),
        "role" => role(ctx, args),
        "remove" => remove(ctx, args),
        "leave" => leave(ctx, args),
        "forget" => forget(ctx, args),
        "owner-transfer" => owner_transfer(ctx, args),
        other => Err(Usage(format!("unknown command {other}")).into()),
    }
}

// ---------------------------------------------------------------- shared

/// This device on `team`: its key and the role the member list gives it
/// (`None` once removed).
pub(super) struct Signer {
    pub identity: DeviceIdentity,
    pub device: String,
    pub role: Option<Role>,
}

pub(super) fn signer(ctx: &Ctx, team: &TeamId, roster: &LauncherStore) -> Result<Signer> {
    let identity = ctx.identity(team)?;
    let device = identity.public().device_id();
    let role = roster::role_of(roster, &device)?;
    Ok(Signer {
        identity,
        device,
        role,
    })
}

pub(super) fn is_admin(role: Option<Role>) -> bool {
    matches!(role, Some(Role::Owner | Role::Admin))
}

/// The refusal of 5.1 for an admin-level change one signature cannot make.
pub fn cosign_text(action: &str) -> String {
    cant(
        action,
        "this team needs a second admin's signature for it and this sshub cannot collect it yet",
        &["It needs a newer sshub.", "Nothing was changed."],
    )
}

/// The refusal when a role change needs the second admin's signature of a company team.
pub fn role_cosign_text(target_is_admin: bool) -> String {
    if target_is_admin {
        cosign_text("change an admin's role")
    } else {
        cant(
            "add an admin",
            "adding another admin needs a second admin's signature, which comes with a newer sshub",
            &["Nothing was changed."],
        )
    }
}

fn op_hex(op: &sshub_sync_proto::oplog::Op) -> String {
    hex::encode(op.hash())
}

/// `{"op":"<hex64>"}`, the JSON of `leave` and every owner-transfer form.
pub fn op_json(hash: &[u8; 32]) -> serde_json::Value {
    serde_json::json!({ "op": hex::encode(hash) })
}

fn member_name(rows: &[MemberRow], member: &MemberId) -> String {
    rows.iter()
        .find(|r| r.member == *member)
        .map_or_else(|| member.hex(), |r| r.member_name.clone())
}

/// Typed confirmation: the person types `expected` back.
fn confirm_typed(expected: &str) -> bool {
    tty::read_line(&format!("Type {expected} to confirm:")).is_ok_and(|l| l.trim() == expected)
}

pub fn typed_needed_text(action: &str) -> String {
    cant(
        action,
        "this needs a typed confirmation",
        &[
            "Run it in a terminal or repeat with --yes.",
            "Nothing was changed.",
        ],
    )
}

// ------------------------------------------------------------------ list

#[derive(Serialize, Debug, PartialEq)]
pub struct SpaceJson {
    pub space: String,
    pub name: String,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TeamListRow {
    pub team: String,
    pub name: String,
    pub role: String,
    pub spaces: Vec<SpaceJson>,
    pub hub: String,
}

/// One line per team.
pub fn list_text(rows: &[TeamListRow]) -> String {
    let mut out = String::new();
    for r in rows {
        let spaces: Vec<&str> = r.spaces.iter().map(|s| s.name.as_str()).collect();
        out.push_str(&format!(
            "{} ({}) {}  spaces: {}  hub {}\n",
            r.name,
            r.role,
            r.team,
            if spaces.is_empty() {
                "none".to_string()
            } else {
                spaces.join(", ")
            },
            r.hub
        ));
    }
    out
}

fn list(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = parse(args, &Spec::default())?;
    p.exactly(0, "team list [--json]")?;
    let mut rows = Vec::new();
    for (team, name) in ctx.teams()? {
        let roster = ctx.roster(&team)?;
        if !ctx.joined(&roster) {
            rows.push(TeamListRow {
                team: team.hex(),
                name,
                role: "incomplete".to_string(),
                spaces: Vec::new(),
                hub: String::new(),
            });
            continue;
        }
        let me = signer(ctx, &team, &roster)?;
        rows.push(TeamListRow {
            team: team.hex(),
            name,
            // a removed device has no role; it shows as "removed" until forgotten
            role: me.role.map_or("removed", role_name).to_string(),
            spaces: crate::team::view::visible_spaces(&ctx.paths, &team, &roster, &me.device)?
                .into_iter()
                .map(|s| SpaceJson {
                    space: s.share.hex(),
                    name: s.name,
                })
                .collect(),
            hub: roster::hub(&roster)?.address,
        });
    }
    if p.json() {
        print_json(&rows)?;
    } else if rows.is_empty() {
        println!("No teams on this computer. Join one with sshub team join <link>.");
    } else {
        print!("{}", list_text(&rows));
    }
    Ok(0)
}

// --------------------------------------------------------------- members

#[derive(Serialize, Debug, PartialEq)]
pub struct MemberRowJson {
    pub member: String,
    pub member_name: String,
    pub device: String,
    pub device_name: String,
    pub role: &'static str,
    pub state: &'static str,
    pub recovery: bool,
    pub chain_len: u32,
}

/// Rows of `team members --json`: relay out, removed devices only with
/// `all`, sorted by member name then device name.
pub fn member_rows(rows: &[MemberRow], all: bool) -> Vec<MemberRowJson> {
    let mut out: Vec<MemberRowJson> = rows
        .iter()
        .filter(|r| r.role != Role::Relay)
        .filter(|r| all || !matches!(r.state, MemberState::Cut))
        .map(|r| MemberRowJson {
            member: r.member.hex(),
            member_name: r.member_name.clone(),
            device: r.device.clone(),
            device_name: r.name.clone(),
            role: role_name(r.role),
            state: match r.state {
                MemberState::Active => "active",
                MemberState::Held => "held",
                MemberState::Cut => "cut",
            },
            recovery: r.is_recovery,
            chain_len: r.chain_len,
        })
        .collect();
    out.sort_by(|a, b| {
        (&a.member_name, &a.device_name, &a.device).cmp(&(
            &b.member_name,
            &b.device_name,
            &b.device,
        ))
    });
    out
}

/// One line per device; the user words for the two states a person can see.
pub fn members_text(rows: &[MemberRowJson]) -> String {
    let mut out = String::new();
    for r in rows {
        let state = match r.state {
            "cut" => "removed",
            "held" => "waiting for an earlier change",
            s => s,
        };
        out.push_str(&format!(
            "{}  {}  {}  {}{}\n",
            r.member_name,
            r.device_name,
            r.role,
            state,
            if r.recovery { "  recovery phrase" } else { "" }
        ));
    }
    out
}

fn members(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &["all"],
        values: &[],
    };
    let p = parse(args, &spec)?;
    p.exactly(0, "team members [--all] [--json]")?;
    let team = ctx.team(&p, "list members")?;
    let roster = ctx.roster(&team)?;
    let rows = member_rows(&roster::members(&roster)?, p.switch("all"));
    if p.json() {
        print_json(&rows)?;
    } else {
        print!("{}", members_text(&rows));
    }
    Ok(0)
}

// ------------------------------------------------------------------ role

fn role(ctx: &Ctx, args: &[String]) -> Result<i32> {
    const USAGE: &str = "team role <member> <admin|writer|reader>";
    let p = parse(args, &Spec::default())?;
    let [sel, role_arg] = p.exactly(2, USAGE)? else {
        unreachable!("exactly(2) returns two");
    };
    let new_role = parse_role(role_arg).ok_or_else(|| {
        Usage(format!(
            "{role_arg} is not a role; use admin, writer or reader"
        ))
    })?;
    let team = ctx.team(&p, "change a role")?;
    let roster = ctx.roster(&team)?;
    let target = ctx.member(&roster, sel, "change a role")?;
    let rows = roster::members(&roster)?;
    let name = member_name(&rows, &target);
    let action = format!("change {name}'s role");
    let me = signer(ctx, &team, &roster)?;
    let target_role = rows
        .iter()
        .find(|r| r.member == target && !matches!(r.state, MemberState::Cut))
        .map(|r| r.role);
    if !is_admin(me.role) {
        return Err(refuse(cant(
            &action,
            "you are not an admin",
            &[
                "Ask an admin.",
                &format!("sshub team role {name} {role_arg}."),
            ],
        )));
    }
    if target_role == Some(Role::Owner) {
        return Err(refuse(cant(
            &action,
            &format!("{name} is the owner"),
            &[
                "Ownership moves only by a handover.",
                "sshub team owner-transfer <member>.",
            ],
        )));
    }
    let target_is_admin = target_role == Some(Role::Admin);
    if (target_is_admin || new_role == Role::Admin) && roster::policy(&roster)?.k_eff >= 2 {
        return Err(refuse(role_cosign_text(target_is_admin)));
    }
    let ops =
        roster::set_role(&ctx.paths, ctx.secrets(), &team, &target, new_role).map_err(|e| {
            match e.downcast_ref::<crate::team::roster::Refused>() {
                Some(r) if r.code == "cosign-later" => refuse(role_cosign_text(target_is_admin)),
                _ => refuse(cant(&action, &format!("{e:#}"), &["Nothing was changed."])),
            }
        })?;
    let d = deliver(ctx, &team);
    if p.json() {
        print_json(
            &d.json(serde_json::json!({ "ops": ops.iter().map(op_hex).collect::<Vec<_>>() })),
        )?;
    } else {
        println!(
            "Changed {name} to {}: {}",
            role_name(new_role),
            role_phrase(new_role)
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------- remove

/// Minutes since the last good round when the view is older than five
/// minutes, [`NEVER`] when there was none, `None` when it is fresh.
pub fn view_is_stale(last: Option<i64>, now: i64) -> Option<i64> {
    match last {
        None => Some(NEVER),
        Some(at) if now - at > FRESH_SECS => Some((now - at) / 60),
        Some(_) => None,
    }
}

/// What the refusals of `team remove` look at.
pub struct RemoveFacts {
    pub signer_role: Option<Role>,
    /// The signer removes (a device of) his own member.
    pub signer_is_target: bool,
    pub signer_chain: u32,
    pub target_role: Role,
    pub target_chain: u32,
    pub active_owners: usize,
    pub k_eff: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RemoveRefusal {
    NotAdmin,
    IsOwner,
    LastOwner,
    AdminNeedsSenior,
    Cosign,
}

/// The member-level refusals (not an admin, owner, last owner, seniority) describe removing a whole
/// member. Cutting ONE device (`--device`) is not that, whoever's it is: an admin may cut a
/// recovery device of the owner and the devices it added (design 4.3 rule d), a member his own
/// junior device. Every `--device` goes straight to `roster::remove_device`, whose append
/// pre-judges the cut with the authority and gives the exact refusal.
pub fn member_precheck_applies(only_device: Option<&str>) -> bool {
    only_device.is_none()
}

/// The reasons of 5.1 in their order. Rule (c) of the authority model: the
/// owner or a strictly senior admin (smaller chain) removes an admin alone;
/// anyone else needs `k_eff` signatures, which one signature cannot give once
/// `k_eff >= 2`.
pub fn remove_refusal(f: &RemoveFacts) -> Option<RemoveRefusal> {
    if !is_admin(f.signer_role) && !f.signer_is_target {
        return Some(RemoveRefusal::NotAdmin);
    }
    if f.target_role == Role::Owner {
        if !f.signer_is_target {
            return Some(RemoveRefusal::IsOwner);
        }
        if f.active_owners <= 1 {
            return Some(RemoveRefusal::LastOwner);
        }
    }
    if f.target_role == Role::Admin && !f.signer_is_target {
        let senior = f.signer_role == Some(Role::Owner) || f.signer_chain < f.target_chain;
        if !senior {
            // At k_eff 1 an equal or junior admin is refused by seniority; from 2 up an equal one
            // would need a second signature, which this sshub cannot collect yet.
            return Some(if f.k_eff >= 2 && f.signer_chain == f.target_chain {
                RemoveRefusal::Cosign
            } else {
                RemoveRefusal::AdminNeedsSenior
            });
        }
    }
    None
}

pub fn remove_refusal_text(name: &str, r: &RemoveRefusal) -> String {
    let action = format!("remove {name}");
    match r {
        RemoveRefusal::NotAdmin => cant(
            &action,
            "you are not an admin",
            &["Ask an admin.", &format!("sshub team remove {name}.")],
        ),
        RemoveRefusal::IsOwner => cant(
            &action,
            &format!("{name} is the owner"),
            &[
                "Only the owner can hand over ownership.",
                "sshub team owner-transfer <member>.",
            ],
        ),
        RemoveRefusal::LastOwner => cant(
            &action,
            "you cannot remove the last owner; transfer ownership first",
            &[
                "The owner can do that.",
                "sshub team owner-transfer <member>.",
            ],
        ),
        RemoveRefusal::AdminNeedsSenior => cant(
            &action,
            &format!(
                "{name} is an admin, and removing an admin needs the owner or a more senior admin"
            ),
            &["Ask the owner.", &format!("sshub team remove {name}.")],
        ),
        RemoveRefusal::Cosign => cosign_text("remove an admin"),
    }
}

/// `minutes` is what `view_is_stale` returned.
pub fn stale_text(name: &str, minutes: i64) -> String {
    let age = if minutes == NEVER {
        "has never been refreshed".to_string()
    } else {
        format!("is {minutes} minutes old")
    };
    cant(
        &format!("remove {name}"),
        &format!("your view of the team {age} and members added since may be missing"),
        &[
            "Run sshub sync-now first, or repeat with --confirm-stale.",
            "Nothing was changed.",
        ],
    )
}

pub fn not_a_device_text(name: &str, device: &str) -> String {
    cant(
        &format!("remove {device}"),
        &format!("it is not a device of {name}"),
        &[
            "Pick one from sshub team members.",
            &format!("sshub team remove {name} --device <id>."),
        ],
    )
}

/// The removal screen of design 4.4 reduced to the three lines Stage 1 can
/// fill: no stored team passwords exist yet, so only the lock-out is real.
pub fn removal_screen(name: &str, devices: usize, cascade: &[(String, String)]) -> String {
    let lock = if devices == 1 {
        format!("1 device of {name} stops syncing")
    } else {
        format!("{devices} devices of {name} stop syncing")
    };
    let also = if cascade.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = cascade.iter().map(|(n, _)| n.as_str()).collect();
        format!(
            "; also removes {} members he added: {}",
            names.len(),
            names.join(", ")
        )
    };
    format!(
        "Old passwords {name} could read: none, spaces hold hosts only. Passwords saved before: nothing is stored for team spaces yet\n\
         Future passwords: nothing to seal\n\
         Locking out: {lock}{also}\n"
    )
}

/// The two confirmations of `team remove`: a stale view needs
/// `--confirm-stale`, a missing terminal needs `--yes`. `Some(refusal)` when
/// one is missing; stale is checked first.
pub fn remove_gate(
    name: &str,
    last_round: Option<i64>,
    now: i64,
    confirmed_stale: bool,
    yes: bool,
    has_tty: bool,
) -> Option<String> {
    if let Some(minutes) = view_is_stale(last_round, now) {
        if !confirmed_stale {
            return Some(stale_text(name, minutes));
        }
    }
    (!yes && !has_tty).then(|| typed_needed_text(&format!("remove {name}")))
}

pub const REMOVE_SPEC: Spec = Spec {
    switches: &["yes", "confirm-stale"],
    values: &["device"],
};

#[derive(Serialize)]
struct RemoveJson {
    ops: Vec<String>,
    cut: Vec<String>,
}

/// The ops of a removal: the whole member, or one device of him.
fn removal_ops(
    ctx: &Ctx,
    team: &TeamId,
    target: &MemberId,
    only_device: Option<&str>,
    opts: RemoveOpts,
) -> Result<Vec<sshub_sync_proto::oplog::Op>> {
    Ok(match only_device {
        Some(d) => vec![roster::remove_device(
            &ctx.paths,
            ctx.secrets(),
            team,
            target,
            &d.to_string(),
            opts,
        )?],
        None => roster::remove_member(&ctx.paths, ctx.secrets(), team, target, opts)?.ops,
    })
}

/// What the team's own rules said to a removal, in the words of 3.14 (never the code).
pub(crate) fn remove_error(name: &str, e: anyhow::Error) -> anyhow::Error {
    use crate::team::roster::Refused;
    let Some(r) = e.downcast_ref::<Refused>() else {
        return e;
    };
    let text = match r.code {
        "cosign-later" => cosign_text("remove an admin"),
        "equal-rank" | "junior-cut-senior" | "cut-dominates" => {
            remove_refusal_text(name, &RemoveRefusal::AdminNeedsSenior)
        }
        "cut-owner" => remove_refusal_text(name, &RemoveRefusal::IsOwner),
        _ => return e,
    };
    refuse(text)
}

fn remove(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = parse(args, &REMOVE_SPEC)?;
    let [sel] = p.exactly(
        1,
        "team remove <member> [--device <id>] [--yes] [--confirm-stale]",
    )?
    else {
        unreachable!("exactly(1) returns one");
    };
    let team = ctx.team(&p, "remove a member")?;
    let roster = ctx.roster(&team)?;
    let target = ctx.member(&roster, sel, "remove a member")?;
    let rows = roster::members(&roster)?;
    let name = member_name(&rows, &target);
    let me = signer(ctx, &team, &roster)?;
    let only_device = p.value("device").map(str::to_string);
    let mine = rows.iter().find(|r| r.device == me.device);
    let theirs: Vec<&MemberRow> = rows
        .iter()
        .filter(|r| r.member == target && !matches!(r.state, MemberState::Cut))
        .collect();
    if let Some(dev) = &only_device {
        if !theirs.iter().any(|r| &r.device == dev) {
            return Err(refuse(not_a_device_text(&name, dev)));
        }
    }
    let mut owners: Vec<MemberId> = rows
        .iter()
        .filter(|r| r.role == Role::Owner && matches!(r.state, MemberState::Active))
        .map(|r| r.member)
        .collect();
    owners.sort();
    owners.dedup();
    let facts = RemoveFacts {
        signer_role: me.role,
        signer_is_target: mine.is_some_and(|m| m.member == target),
        signer_chain: mine.map_or(u32::MAX, |m| m.chain_len),
        target_role: theirs.first().map_or(Role::Reader, |r| r.role),
        target_chain: theirs.iter().map(|r| r.chain_len).min().unwrap_or(u32::MAX),
        active_owners: owners.len(),
        k_eff: roster::policy(&roster)?.k_eff,
    };
    if member_precheck_applies(only_device.as_deref()) {
        if let Some(r) = remove_refusal(&facts) {
            return Err(refuse(remove_refusal_text(&name, &r)));
        }
    }
    let last = client::last_round(&ctx.paths, &team)?
        .filter(|l| l.ok)
        .map(|l| l.at);
    let confirmed_stale = p.switch("confirm-stale");
    let yes = p.switch("yes");
    if let Some(text) = remove_gate(&name, last, ctx.now(), confirmed_stale, yes, tty::is_tty()) {
        return Err(refuse(text));
    }
    let preview = roster::removal_preview(&ctx.paths, &team, &target)?;
    let cut: Vec<String> = match &only_device {
        Some(d) => vec![d.clone()],
        None => preview.devices.clone(),
    };
    let cascade: Vec<(String, String)> = if only_device.is_some() {
        Vec::new()
    } else {
        preview
            .cascade
            .iter()
            .map(|c| (c.member_name.clone(), c.added_by.clone()))
            .collect()
    };
    eprint!("{}", removal_screen(&name, cut.len(), &cascade));
    if !yes && !confirm_typed(&name) {
        return Err(refuse(cant(
            &format!("remove {name}"),
            "the name you typed did not match",
            &["Nothing was changed."],
        )));
    }
    let opts = RemoveOpts { confirmed_stale };
    let removed = removal_ops(ctx, &team, &target, only_device.as_deref(), opts)
        .map_err(|e| remove_error(&name, e))?;
    let ops: Vec<String> = removed.iter().map(op_hex).collect();
    let d = deliver(ctx, &team);
    if p.json() {
        print_json(&d.json(serde_json::to_value(RemoveJson { ops, cut })?))?;
    } else {
        println!("Removed {name}");
        if let Some(first) = removed.first() {
            if let Ok(r) = seen::receipts(&roster, &first.hash()) {
                if r.total > 0 {
                    println!("{} of {} devices have confirmed", r.reported, r.total);
                }
            }
        }
    }
    Ok(0)
}

// ----------------------------------------------------------------- leave

fn leave(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec {
        switches: &["yes"],
        values: &[],
    };
    let p = parse(args, &spec)?;
    p.exactly(0, "team leave [--yes]")?;
    let team = ctx.team(&p, "leave")?;
    let roster = ctx.roster(&team)?;
    let me = signer(ctx, &team, &roster)?;
    let team_name = roster::policy(&roster)?.name;
    let rows = roster::members(&roster)?;
    let sole_owner = me.role == Some(Role::Owner)
        && rows
            .iter()
            .filter(|r| r.role == Role::Owner && matches!(r.state, MemberState::Active))
            .all(|r| r.device == me.device);
    if sole_owner {
        return Err(refuse(cant(
            "leave",
            "you are the owner",
            &["Transfer ownership first with sshub team owner-transfer <member>."],
        )));
    }
    if !p.switch("yes") {
        if !tty::is_tty() {
            return Err(refuse(typed_needed_text(&format!("leave {team_name}"))));
        }
        if !confirm_typed(&team_name) {
            return Err(refuse(cant(
                &format!("leave {team_name}"),
                "the name you typed did not match",
                &["Nothing was changed."],
            )));
        }
    }
    let op = roster::leave(&ctx.paths, ctx.secrets(), &team)?;
    let d = deliver(ctx, &team);
    if p.json() {
        print_json(&d.json(op_json(&op.hash())))?;
    } else {
        println!("You left {team_name}");
    }
    Ok(0)
}

// ---------------------------------------------------------------- forget

fn forget(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let p = parse(args, &Spec::default())?;
    let [sel] = p.exactly(1, "team forget <team>")? else {
        unreachable!("exactly(1) returns one");
    };
    let action = "forget a team";
    let team = ctx.team_by(sel, action)?.ok_or_else(|| {
        refuse(cant(
            action,
            &format!("there is no team {sel} on this profile"),
            &["Run sshub team list."],
        ))
    })?;
    let name = ctx
        .teams()?
        .into_iter()
        .find(|(t, _)| *t == team)
        .map_or_else(|| sel.clone(), |(_, n)| n);
    domain::forget(&ctx.paths, ctx.secrets(), &team)?;
    if p.json() {
        print_json(&serde_json::json!({ "team": team.hex() }))?;
    } else {
        println!("Removed {name} from this computer");
    }
    Ok(0)
}

// --------------------------------------------------------- owner-transfer

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferMode {
    Direct,
    Propose,
    Confirm,
    Cancel,
}

/// The reasons `Can't transfer ownership` is refused before any op is built.
/// `admins` counts the active admins (not the owner).
pub fn transfer_refusal(mode: TransferMode, role: Option<Role>, admins: usize) -> Option<String> {
    const ACTION: &str = "transfer ownership";
    match mode {
        TransferMode::Direct if role != Some(Role::Owner) => Some(cant(
            ACTION,
            "only the owner can hand over ownership directly",
            &[
                "Ask the owner, or propose it as an admin.",
                "sshub team owner-transfer --propose <member>.",
            ],
        )),
        TransferMode::Propose | TransferMode::Confirm if role != Some(Role::Admin) => Some(cant(
            ACTION,
            if role == Some(Role::Owner) {
                "you are the owner and can hand over directly"
            } else {
                "you are not an admin"
            },
            &[
                "Only an admin proposes or confirms a handover.",
                "sshub team owner-transfer <member>.",
            ],
        )),
        TransferMode::Propose if admins < 2 => Some(cant(
            ACTION,
            "a handover without the owner needs at least two admins",
            &["Ask the owner.", "sshub team owner-transfer <member>."],
        )),
        _ => None,
    }
}

/// An error of an ownership handover as the refusal a person reads. The authority voids a cancel from a
/// device that was not an owner device when the handover was proposed (`seq`): that is the one reason
/// worth its own words.
pub(crate) fn transfer_error(mode: TransferMode, e: anyhow::Error) -> anyhow::Error {
    const ACTION: &str = "transfer ownership";
    let void_seq = e
        .downcast_ref::<crate::team::roster::Refused>()
        .is_some_and(|r| r.code == "seq");
    if mode == TransferMode::Cancel && void_seq {
        return refuse(cant(
            ACTION,
            "only a device of the owner at the time of the proposal can cancel it",
            &["Ask the owner."],
        ));
    }
    refuse(cant(ACTION, &format!("{e:#}"), &["Nothing was changed."]))
}

fn owner_transfer(ctx: &Ctx, args: &[String]) -> Result<i32> {
    const ACTION: &str = "transfer ownership";
    const USAGE: &str =
        "team owner-transfer <member> | --propose <member> | --confirm <op> | --cancel <op>";
    let spec = Spec {
        switches: &[],
        values: &["propose", "confirm", "cancel"],
    };
    let p = parse(args, &spec)?;
    let (mode, arg): (TransferMode, String) = match (
        p.value("propose"),
        p.value("confirm"),
        p.value("cancel"),
        p.pos.as_slice(),
    ) {
        (Some(m), None, None, []) => (TransferMode::Propose, m.to_string()),
        (None, Some(o), None, []) => (TransferMode::Confirm, o.to_string()),
        (None, None, Some(o), []) => (TransferMode::Cancel, o.to_string()),
        (None, None, None, [m]) => (TransferMode::Direct, m.clone()),
        _ => return Err(Usage(USAGE.to_string()).into()),
    };
    let team = ctx.team(&p, ACTION)?;
    let roster = ctx.roster(&team)?;
    let me = signer(ctx, &team, &roster)?;
    let rows = roster::members(&roster)?;
    let mut admins: Vec<MemberId> = rows
        .iter()
        .filter(|r| r.role == Role::Admin && matches!(r.state, MemberState::Active))
        .map(|r| r.member)
        .collect();
    admins.sort();
    admins.dedup();
    if let Some(text) = transfer_refusal(mode, me.role, admins.len()) {
        return Err(refuse(text));
    }
    let (paths, store) = (&ctx.paths, ctx.secrets());
    let built = match mode {
        TransferMode::Direct | TransferMode::Propose => {
            let target = ctx.member(&roster, &arg, ACTION)?;
            if rows
                .iter()
                .any(|r| r.member == target && r.role == Role::Owner)
            {
                return Err(refuse(cant(
                    ACTION,
                    &format!("{} is already the owner", member_name(&rows, &target)),
                    &["Nothing needs doing."],
                )));
            }
            if mode == TransferMode::Direct {
                owner::transfer(paths, store, &team, &target)
            } else {
                owner::propose(paths, store, &team, &target)
            }
        }
        TransferMode::Confirm => owner::confirm(paths, store, &team, &arg),
        TransferMode::Cancel => owner::cancel(paths, store, &team, &arg),
    };
    let op = built.map_err(|e| transfer_error(mode, e))?;
    let d = deliver(ctx, &team);
    if p.json() {
        print_json(&d.json(op_json(&op.hash())))?;
    } else {
        match mode {
            TransferMode::Direct => println!("Ownership handed over"),
            TransferMode::Propose => println!("Handover proposed: {}", op_hex(&op)),
            TransferMode::Confirm => println!("Handover confirmed"),
            TransferMode::Cancel => println!("Handover cancelled"),
        }
    }
    Ok(0)
}
