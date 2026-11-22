//! `sshub team ...` and the Hub's process entry points (`team-hub`,
//! `team-serve`, `team-goodbye`, `team-claim-serve`, and `team-forge` under
//! the `team-test-forger` feature).
//!
//! Headless like `sync-*`: dispatched by `main.rs` before the launcher
//! database is opened, and the Hub entry points own stdout for frames. Exit
//! 0 ok, 1 a refusal or failure, 2 usage.

use anyhow::Result;

use crate::profile::ProfilePaths;

pub mod args;
pub mod ctx;

pub(crate) mod create;
pub(crate) mod hubcmd;
pub(crate) mod invite;
pub(crate) mod members;
pub(crate) mod policy;
pub(crate) mod recovery;
pub(crate) mod space;
pub(crate) mod status_cmd;
pub(crate) mod tty;

use ctx::Ctx;

/// The text of a refusal (`Can't <action>: <reason>. ...`), printed to stderr
/// as is; exit 1, nothing changed.
#[derive(Debug)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refusal {}

/// A usage error; exit 2.
#[derive(Debug)]
pub struct Usage(pub String);

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Usage {}

/// `Err(refuse(text))` ends a verb with a refusal.
pub fn refuse(text: String) -> anyhow::Error {
    anyhow::Error::new(Refusal(text))
}

/// Print one JSON value on stdout.
pub fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string(v)?);
    Ok(())
}

/// Whether the Hub got what a verb just signed. Every admin verb that appends to the member list
/// pushes it with one round through [`deliver`]; the op is saved here either way, so a failed
/// round is not a failed verb: it exits 0, says so plainly on stderr, and `--json` gets
/// `"delivered"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Delivery {
    why: Option<String>,
}

impl Delivery {
    pub(crate) fn delivered(&self) -> bool {
        self.why.is_none()
    }

    /// The line for stderr when the Hub did not get it.
    pub(crate) fn note(&self, team: &sshub_sync_proto::team::TeamId) -> Option<String> {
        let why = crate::team::words::humanize(self.why.as_deref()?);
        Some(format!(
            "Saved here, but the Hub did not get it yet ({}). It goes out with your next sync: sshub sync-now --team {}.",
            why.trim_end_matches('.'),
            team.hex()
        ))
    }

    /// `value` with `"delivered": true|false` added, always: a script cannot tell "delivered" from
    /// "an older sshub without the field" when the key is absent.
    pub(crate) fn json(&self, mut value: serde_json::Value) -> serde_json::Value {
        if let Some(o) = value.as_object_mut() {
            o.insert(
                "delivered".to_string(),
                serde_json::Value::Bool(self.delivered()),
            );
        }
        value
    }
}

/// What a round says about delivery: the member-list part of it must have succeeded.
pub(crate) fn delivery_of(result: &Result<crate::team::client::TeamRoundReport>) -> Delivery {
    let why = match result {
        Ok(report) => report.roster.as_ref().err().cloned(),
        Err(e) => Some(format!("{e:#}")),
    };
    Delivery { why }
}

/// One roster-and-spaces round, after an append. A failure is said once on stderr, never raised.
pub(crate) fn deliver(ctx: &Ctx, team: &sshub_sync_proto::team::TeamId) -> Delivery {
    let d = delivery_of(&crate::team::client::round(&ctx.paths, team));
    if let Some(note) = d.note(team) {
        eprintln!("{note}");
    }
    d
}

/// The first argument of `sshub team-forge ...` only exists under the feature.
const HUB_PROCESS: &[&str] = &["team-hub", "team-serve", "team-goodbye", "team-claim-serve"];

pub fn is_team_command(cmd: &str) -> bool {
    cmd == "team" || HUB_PROCESS.contains(&cmd) || forger_command(cmd)
}

#[cfg(feature = "team-test-forger")]
fn forger_command(cmd: &str) -> bool {
    cmd == "team-forge"
}

#[cfg(not(feature = "team-test-forger"))]
fn forger_command(_cmd: &str) -> bool {
    false
}

/// Every verb of `sshub team`, in help order.
pub const VERBS: &[&str] = &[
    "create",
    "invite",
    "approve",
    "join",
    "add-device",
    "status",
    "list",
    "members",
    "role",
    "remove",
    "leave",
    "forget",
    "owner-transfer",
    "space",
    "publish",
    "unpublish",
    "review",
    "recovery",
    "policy",
    "export-roster",
    "hub-rekey",
];

/// Run `cmd` (`team` or a Hub process name) with the arguments after it.
pub fn run(
    cmd: &str,
    args: &[String],
    resolve: impl FnOnce() -> Result<ProfilePaths>,
) -> Result<i32> {
    // The Hub entry points take their arguments verbatim: `team-serve` reads
    // SSH_ORIGINAL_COMMAND and owns stdout, none of them print team help.
    if HUB_PROCESS.contains(&cmd) || forger_command(cmd) {
        let paths = match resolve() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("sshub: {e:#}");
                return Ok(1);
            }
        };
        return run_process(cmd, &paths, args);
    }
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        super::help::print_command_help("team");
        return Ok(if args.is_empty() { 2 } else { 0 });
    }
    let verb = args[0].as_str();
    if !VERBS.contains(&verb) {
        eprintln!("sshub: unknown team command '{verb}'");
        eprintln!("       run `sshub team --help` for the list");
        return Ok(2);
    }
    let paths = match resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("sshub: {e:#}");
            return Ok(1);
        }
    };
    let ctx = Ctx::new(paths);
    Ok(match dispatch(&ctx, verb, &args[1..]) {
        Ok(code) => code,
        Err(e) => report(verb, &e),
    })
}

/// The `Can't <action>` words of a verb, for an error no verb text covered.
fn action_of(verb: &str) -> &str {
    match verb {
        "remove" => "remove a member",
        "role" => "change a role",
        "owner-transfer" => "transfer ownership",
        "invite" => "invite someone",
        "approve" => "approve",
        "publish" => "publish a host",
        "unpublish" => "unpublish a host",
        "space" => "change a space",
        "review" => "review changes",
        "leave" => "leave",
        "recovery" => "use the recovery phrase",
        "policy" => "change the policy",
        "create" => "create the team",
        other => other,
    }
}

/// A verb's error as its exit code and the lines to print. A rule refusal
/// (`team-void:<code>`) never prints its code, whatever wrapped it.
pub(crate) fn error_text(verb: &str, e: &anyhow::Error) -> (i32, String) {
    if let Some(r) = e.downcast_ref::<Refusal>() {
        (1, crate::team::words::humanize(&r.to_string()))
    } else if let Some(u) = e.downcast_ref::<Usage>() {
        (
            2,
            format!("sshub: team {verb}: {u}\n       run `sshub team --help` for usage"),
        )
    } else if let Some(r) = e.downcast_ref::<crate::team::roster::Refused>() {
        let text = crate::team::words::humanize(&r.to_string());
        (
            1,
            crate::team::words::cant(action_of(verb), &text, &["Nothing was changed."]),
        )
    } else {
        (
            1,
            crate::team::words::humanize(&format!("sshub: team {verb}: {e:#}")),
        )
    }
}

/// Turn a verb's error into its exit code and message.
fn report(verb: &str, e: &anyhow::Error) -> i32 {
    let (code, text) = error_text(verb, e);
    eprintln!("{text}");
    code
}

fn dispatch(ctx: &Ctx, verb: &str, args: &[String]) -> Result<i32> {
    match verb {
        "create" => create::run(ctx, args),
        "invite" | "approve" | "join" | "add-device" => invite::run(ctx, verb, args),
        "recovery" => recovery::run(ctx, args),
        "status" => status_cmd::run(ctx, args),
        "list" | "members" | "role" | "remove" | "leave" | "forget" | "owner-transfer" => {
            members::run(ctx, verb, args)
        }
        "policy" => policy::run(ctx, args),
        "space" | "publish" | "unpublish" | "review" => space::run(ctx, verb, args),
        "export-roster" | "hub-rekey" => hubcmd::run(ctx, verb, args),
        other => Err(anyhow::Error::new(Usage(format!(
            "unknown command {other}"
        )))),
    }
}

/// `team-hub`, `team-serve`, `team-goodbye`, `team-claim-serve`, `team-forge`:
/// one call into lane H's entry point (or the forger) with the raw arguments.
/// `team-serve` and `team-goodbye` are the sshd forced commands: the single
/// parser of `--device` / `--invite` lives in `hub::main_serve`.
fn run_process(cmd: &str, paths: &ProfilePaths, args: &[String]) -> Result<i32> {
    match cmd {
        "team-hub" => crate::team::hub::main_hub_admin(paths, args),
        "team-serve" => crate::team::hub::main_serve(paths, args),
        "team-goodbye" => crate::team::hub::main_goodbye(paths, args),
        "team-claim-serve" => crate::team::hub::main_claim_serve(paths, args),
        #[cfg(feature = "team-test-forger")]
        "team-forge" => crate::team::forger::main_forge(paths, args),
        other => anyhow::bail!("unknown command {other}"),
    }
}
