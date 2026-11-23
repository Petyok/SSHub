//! `sshub host` subcommand dispatch.

use std::io::{self, IsTerminal, Read};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::app::{
    add_share_net_args, optional_field, parse_tags, prepare_cli_session_argv,
    resolve_pending_secret, resolved_session_argv, session_argv_for_entry, SortMode,
};
use crate::cli::context::{dim, qualified_name, CliContext, HostTarget};
use crate::cli::filter::apply_filters;
use crate::cli::output::{
    format_host_list_plain, format_host_plain, format_resolve_plain, host_record_json,
    host_resolve_json, now_ts, parse_session_logging, parse_transport, HostRecordJson,
    HostResolveJson,
};
use crate::cli::parse::{self, OutputFormat};
use crate::hosts::duplicate_legacy_to_launcher;
use crate::metadata::{HostMetadata, MetadataStore};
use crate::search::HostSearch;
use crate::session::askpass::AskpassSecret;
use crate::session_log::{
    allocate_log_path, allocate_team_log_path, effective_enabled, wrap_script_command,
};
use crate::session_transport::SessionTransport;
use crate::ssh::materialize_ssh_config_host;
use crate::store::{DeleteHostOutcome, HostSource, HostUpdate, NewHost};
use crate::team::connect::{self, Decision};
use crate::team::view::{self, SharedHost};
use crate::team::words;

pub fn run_host(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let Some(sub) = args.first().map(String::as_str) else {
        host_usage("missing host subcommand");
    };
    let rest = &args[1..];
    match sub {
        "list" => cmd_list(ctx, rest),
        "show" => cmd_show(ctx, rest),
        "resolve" => cmd_resolve(ctx, rest),
        "search" => cmd_search(ctx, rest),
        "connect" => cmd_connect(ctx, rest),
        "add" => cmd_add(ctx, rest),
        "edit" => cmd_edit(ctx, rest),
        "rename" => cmd_rename(ctx, rest),
        "delete" => cmd_delete(ctx, rest),
        "duplicate" => cmd_duplicate(ctx, rest),
        "transfer" => super::transfer::cmd_host_transfer(ctx, rest),
        other => {
            eprintln!("sshub: unknown host subcommand '{other}'");
            host_usage(
                "try: list, show, connect, resolve, search, add, edit, rename, delete, duplicate, transfer",
            );
        }
    }
}

fn cmd_list(ctx: &CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let tags = parse::take_all(&mut args, "--tag");
    let group = parse::take_opt(&mut args, "--group");
    let team = parse::take_flag(&mut args, "--team");
    let json = parse::take_flag(&mut args, "--json");
    let sort = parse::parse_sort(args.as_slice())
        .map_err(anyhow::Error::msg)?
        .unwrap_or(SortMode::Label);
    let fmt = if json {
        OutputFormat::Json
    } else {
        parse::parse_format(args.as_slice()).map_err(anyhow::Error::msg)?
    };

    let indices = apply_filters(&ctx.hosts, &ctx.store, &tags, group.as_deref(), sort)?;

    // A big sync change that is about to be dropped is said once, on stderr, so a script's output stays clean.
    if let Some(line) = crate::sync::health::cli_line(&ctx.store, crate::store::now_ts()) {
        eprintln!("{line}");
    }
    match fmt {
        OutputFormat::Json => {
            let records: Vec<_> = indices
                .iter()
                .map(|&i| host_record_json(&ctx.hosts[i], &ctx.store))
                .collect();
            // Scripts see team servers only when they ask for them.
            let shared_all = if team { ctx.team_hosts() } else { Vec::new() };
            let shared: Vec<&SharedHost> = shared_all
                .iter()
                .filter(|h| shared_in_filter(h, &tags, group.as_deref()))
                .collect();
            let items = list_items(records, &shared, team);
            println!("{}", serde_json::to_string_pretty(&items)?);
        }
        OutputFormat::Plain => {
            let names: Vec<&str> = indices.iter().map(|&i| ctx.hosts[i].name()).collect();
            let shared_all = ctx.team_hosts();
            let shared: Vec<&SharedHost> = shared_all
                .iter()
                .filter(|h| shared_in_filter(h, &tags, group.as_deref()))
                .collect();
            let out = plain_list(&names, &shared, io::stdout().is_terminal());
            if !out.is_empty() {
                println!("{out}");
            }
        }
    }
    Ok(0)
}

fn cmd_show(ctx: &CliContext, args: &[String]) -> Result<i32> {
    let fmt = parse::parse_format(args).map_err(anyhow::Error::msg)?;
    let pos = parse::positional(args);
    let Some(name) = pos.first() else {
        host_usage("show requires <name>");
    };
    let target = ctx.resolve_host(name, false);
    if let Some(text) = unresolved_text("host show", &target, name) {
        eprintln!("{text}");
        return Ok(1);
    }
    let entry = match target {
        HostTarget::Shared(h) => {
            println!("{}", shared_show_text(&h, fmt)?);
            return Ok(0);
        }
        HostTarget::Personal(entry) => entry,
        _ => ctx.host_by_name(name)?,
    };
    let record = host_record_json(entry, &ctx.store);
    match fmt {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&record)?),
        OutputFormat::Plain => println!("{}", format_host_plain(&record)),
    }
    Ok(0)
}

fn cmd_resolve(ctx: &CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let verbose = parse::take_flag(&mut args, "--verbose") || parse::take_flag(&mut args, "-v");
    let fmt = parse::parse_format(&args).map_err(anyhow::Error::msg)?;
    let pos = parse::positional(&args);
    let Some(name) = pos.first() else {
        host_usage("resolve requires <name>");
    };
    let target = ctx.resolve_host(name, false);
    if let Some(text) = unresolved_text("host resolve", &target, name) {
        eprintln!("{text}");
        return Ok(1);
    }
    let entry = match target {
        HostTarget::Shared(h) => {
            println!("{}", shared_resolve_text(&h, fmt)?);
            return Ok(0);
        }
        HostTarget::Personal(entry) => entry,
        _ => ctx.host_by_name(name)?,
    };
    // `has_stored_secret` and the argv depend on the credential being open.
    let resolved = match entry.managed() {
        Some(m) => ctx.store.resolve_connection(m).ok(),
        None => None,
    };
    ctx.ensure_unlocked_for(
        name,
        entry.managed(),
        resolved.as_ref().and_then(|r| r.identity.as_ref()),
        resolved.as_ref().and_then(|r| r.proxy_jump.as_deref()),
    )?;
    let resolve = host_resolve_json(entry, &ctx.store, ctx.password_store(), verbose);
    match fmt {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&resolve)?),
        OutputFormat::Plain => println!("{}", format_resolve_plain(&resolve)),
    }
    Ok(0)
}

fn cmd_search(ctx: &CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let team = parse::take_flag(&mut args, "--team");
    let fmt = parse::parse_format(&args).map_err(anyhow::Error::msg)?;
    let pos = parse::positional(&args);
    let Some(query) = pos.first() else {
        host_usage("search requires <query>");
    };
    let mut search = HostSearch::new();
    let indices = search.update_query(&ctx.hosts, query);
    match fmt {
        OutputFormat::Json => {
            let records: Vec<_> = indices
                .iter()
                .map(|&i| host_record_json(&ctx.hosts[i], &ctx.store))
                .collect();
            let shared_all = if team { ctx.team_hosts() } else { Vec::new() };
            let shared: Vec<&SharedHost> = shared_all
                .iter()
                .filter(|h| shared_matches_query(h, query))
                .collect();
            let items = list_items(records, &shared, team);
            println!("{}", serde_json::to_string_pretty(&items)?);
        }
        OutputFormat::Plain => {
            let names: Vec<&str> = indices.iter().map(|&i| ctx.hosts[i].name()).collect();
            let shared_all = ctx.team_hosts();
            let shared: Vec<&SharedHost> = shared_all
                .iter()
                .filter(|h| shared_matches_query(h, query))
                .collect();
            let out = plain_list(&names, &shared, io::stdout().is_terminal());
            if !out.is_empty() {
                println!("{out}");
            }
        }
    }
    Ok(0)
}

fn cmd_connect(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let verbose = parse::take_flag(&mut args, "--verbose") || parse::take_flag(&mut args, "-v");
    let share_net = parse::take_flag(&mut args, "--share-net");
    let pos = parse::positional(&args);
    let Some(name) = pos.first() else {
        host_usage("connect requires <name>");
    };

    let target = ctx.resolve_host(name, io::stdin().is_terminal());
    if let Some(text) = unresolved_text("connect", &target, name) {
        eprintln!("{text}");
        return Ok(1);
    }
    let entry = match target {
        HostTarget::Shared(h) => {
            // A bare name that found exactly one team server says what it opened.
            if h.name == *name {
                eprintln!("opening {} (team host)", qualified_name(&h));
            }
            return connect_shared(ctx, &h, share_net);
        }
        HostTarget::Personal(entry) => entry.clone(),
        _ => ctx.host_by_name(name)?.clone(),
    };
    let host_name = entry.name().to_string();
    let resolved = match entry.managed() {
        Some(m) => Some(ctx.store.resolve_connection(m)?),
        None => None,
    };
    let effective_identity = resolved.as_ref().and_then(|r| r.identity.as_ref());
    ctx.ensure_unlocked_for(
        &host_name,
        entry.managed(),
        effective_identity,
        resolved.as_ref().and_then(|r| r.proxy_jump.as_deref()),
    )?;
    let (pending_secret, credential_diag) =
        resolve_pending_secret(&entry, effective_identity, ctx.password_store());
    if verbose {
        eprintln!("sshub: {credential_diag}");
    }
    let base_argv = match (entry.managed(), resolved.as_ref()) {
        (Some(m), Some(r)) => resolved_session_argv(m, r),
        _ => session_argv_for_entry(&entry),
    };
    let mut argv = prepare_cli_session_argv(base_argv, pending_secret.is_some(), verbose);
    if share_net {
        if !add_share_net_args(&mut argv, crate::session::share_net::PERMIT_REMOTE_OPEN) {
            eprintln!("sshub: sharing the network needs the ssh transport");
            return Ok(1);
        }
        eprintln!(
            "sshub: sharing this machine's network (web ports only) with {host_name}: use the \
             port ssh reports as \"Allocated port N\" as socks5h://127.0.0.1:N on the host"
        );
    }

    if let Some(cmd) = argv.first() {
        // Best-effort pre-flight. If `which` itself cannot run (missing from
        // PATH), fail open (unwrap_or(false)) rather than blocking a valid ssh:
        // a genuinely missing program is still caught by the spawn error below.
        if Command::new("which")
            .arg(cmd)
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(false)
        {
            eprintln!("sshub: command not found: '{cmd}'");
            return Ok(1);
        }
    }

    let is_mosh = matches!(
        resolved
            .as_ref()
            .map(|r| r.transport)
            .unwrap_or_else(|| entry.session_transport()),
        SessionTransport::Mosh
    );
    let log_enabled = effective_enabled(
        ctx.config.session_logging.enabled,
        entry.session_logging_override(),
    );

    let mut log_path: Option<String> = None;
    if log_enabled && !is_mosh {
        let data_dir = ctx.profile.session_log_base().to_path_buf();
        match allocate_log_path(
            &data_dir,
            &host_name,
            entry.managed().map(|m| m.personal_id()),
        ) {
            Ok(path) => {
                if let Some(wrapped) = wrap_script_command(&path, &argv) {
                    argv = wrapped;
                    log_path = Some(path.parent().unwrap_or(&path).display().to_string());
                } else {
                    eprintln!(
                        "sshub: warning: session logging requested but script(1) unavailable; continuing without transcript"
                    );
                }
            }
            Err(e) => {
                eprintln!("sshub: warning: session logging unavailable: {e:#}");
            }
        }
    } else if log_enabled && is_mosh {
        eprintln!("sshub: warning: session logging skipped for mosh transport");
    }

    let mut askpass_guard = None;
    let mut extra_env: Vec<(String, String)> = Vec::new();
    // The jump hosts' own stored passwords, so a hop that asks is answered with
    // its own, never with the destination's.
    let hops = crate::app::hop_secrets(
        &ctx.store,
        &ctx.hosts,
        ctx.password_store(),
        resolved.as_ref().and_then(|r| r.proxy_jump.as_deref()),
    );
    if pending_secret.is_some() || !hops.is_empty() {
        if let Ok(exe) = crate::session::askpass::helper_exe() {
            if let Ok(guard) = AskpassSecret::staged(pending_secret.as_ref(), &hops) {
                extra_env = guard.env(&exe);
                askpass_guard = Some(guard);
            }
        }
    }

    // For legacy ssh_config hosts entry.managed() is None, so fall back to the
    // resolved SshHost (User / ProxyJump from ~/.ssh/config) rather than logging
    // username=None and via=direct.
    let ssh = entry.ssh_host();
    let username = entry
        .managed()
        .and_then(|m| {
            m.username
                .as_deref()
                .or_else(|| m.identity.as_ref().and_then(|i| i.username.as_deref()))
        })
        .or(ssh.user.as_deref());
    let via = entry
        .managed()
        .and_then(|m| m.proxy_jump.as_deref())
        .or(ssh.proxy_jump.as_deref())
        .unwrap_or("direct");

    let program = argv.first().context("empty connect argv")?;
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..]);
    cmd.stdin(Stdio::inherit());
    cmd.stdout(Stdio::inherit());
    cmd.stderr(Stdio::inherit());
    for (k, v) in &extra_env {
        cmd.env(k, v);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => {
            let _ = ctx.store.log_auth_event(
                &host_name,
                username,
                via,
                "launched",
                "cli connect",
                log_path.as_deref(),
            );
            child
        }
        Err(e) => {
            let msg = format!("spawn failed: {e:#}");
            let _ = ctx
                .store
                .log_auth_event(&host_name, username, via, "fail", &msg, None);
            eprintln!("sshub: {msg}");
            return Ok(1);
        }
    };

    let status = child.wait().context("wait connect child")?;
    let timestamp = now_ts();

    if let Some(id) = entry.managed_id() {
        ctx.store.set_host_last_connected(id, timestamp)?;
        if let Some(idx) = ctx.hosts.iter().position(|e| e.managed_id() == Some(id)) {
            if let crate::app::HostEntry::Managed(m) = &mut ctx.hosts[idx] {
                m.last_connected = Some(timestamp);
            }
        }
    } else {
        ctx.metadata.set_last_connected(entry.name(), timestamp)?;
        if let Some(idx) = ctx.hosts.iter().position(|e| e.name() == entry.name()) {
            if let Some((_, meta)) = ctx.hosts[idx].legacy_mut() {
                meta.last_connected = Some(timestamp);
            }
        }
    }

    drop(askpass_guard);
    Ok(status.code().unwrap_or(1))
}

// ---- shared (team) hosts ----------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `team` object of a shared host in JSON: ids, who added it, its pin.
#[derive(Debug, Serialize)]
pub(crate) struct TeamJson {
    team: String,
    space: String,
    space_name: String,
    uid: String,
    added_by: String,
    first_seen: i64,
    pin: Option<String>,
}

pub(crate) fn team_json(h: &SharedHost) -> TeamJson {
    TeamJson {
        team: h.team.hex(),
        space: h.share.hex(),
        space_name: h.space_name.clone(),
        uid: sshub_sync_proto::uid::uid_hex(&h.host_uid),
        added_by: h.added_by.clone(),
        first_seen: h.first_seen,
        pin: h.fields.pin.as_ref().map(|p| hex(p)),
    }
}

/// A shared host in the keys of a personal one. It has no password, no key
/// and no local row, so those keys are false or null, never read from a store.
pub(crate) fn shared_record(h: &SharedHost) -> HostRecordJson {
    let f = &h.fields;
    HostRecordJson {
        name: qualified_name(h),
        label: f.label.clone().filter(|l| !l.is_empty()),
        address: Some(f.address.clone()),
        user: f.username.clone(),
        port: f.port,
        group: None,
        groups: Vec::new(),
        identity: None,
        proxy_jump: f.proxy_jump.clone(),
        source: "team".to_string(),
        tags: f.tags.clone(),
        environment: f.environment.clone(),
        description: f.notes.clone(),
        favorite: false,
        last_connected: None,
        session_logging: crate::session_log::SessionLoggingOverride::Inherit
            .label()
            .to_string(),
        ping: crate::session_log::SessionLoggingOverride::Off
            .label()
            .to_string(),
        transport: f.transport.clone().unwrap_or_else(|| "ssh".to_string()),
        forward_agent: f.forward_agent,
        remote_command: f.remote_command.clone(),
        os_icon: f.os_icon.clone(),
        has_password: false,
        secret_lookup: None,
        managed_id: None,
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct SharedShowJson {
    #[serde(flatten)]
    host: HostRecordJson,
    team: TeamJson,
}

#[derive(Debug, Serialize)]
pub(crate) struct SharedResolveJson {
    #[serde(flatten)]
    resolve: HostResolveJson,
    team: TeamJson,
}

fn team_plain_lines(h: &SharedHost) -> String {
    format!(
        "Team space: {}\nAdded by: {}\nFirst seen: {}\nFingerprint: {}",
        h.space_name,
        h.added_by,
        words::fmt_time(h.first_seen),
        h.fields
            .pin
            .as_ref()
            .map_or_else(|| "not saved yet".to_string(), connect::fingerprint),
    )
}

/// `host show` of a shared host: the personal text or JSON plus the team part.
pub(crate) fn shared_show_text(h: &SharedHost, fmt: OutputFormat) -> Result<String> {
    Ok(match fmt {
        OutputFormat::Json => serde_json::to_string_pretty(&SharedShowJson {
            host: shared_record(h),
            team: team_json(h),
        })?,
        OutputFormat::Plain => format!(
            "{}\n\n{}",
            format_host_plain(&shared_record(h)),
            team_plain_lines(h)
        ),
    })
}

/// `host resolve` of a shared host: the argv `team::connect` builds, no secret.
pub(crate) fn shared_resolve_text(h: &SharedHost, fmt: OutputFormat) -> Result<String> {
    let resolve = HostResolveJson {
        host: shared_record(h),
        argv: connect::argv(h),
        has_stored_secret: false,
    };
    Ok(match fmt {
        OutputFormat::Json => serde_json::to_string_pretty(&SharedResolveJson {
            resolve,
            team: team_json(h),
        })?,
        OutputFormat::Plain => {
            format!(
                "{}\n\n{}",
                format_resolve_plain(&resolve),
                team_plain_lines(h)
            )
        }
    })
}

/// The stderr text when a typed name is ambiguous or a qualified name matches
/// nothing. An unknown bare name keeps the personal error of `host_by_name`.
pub(crate) fn unresolved_text(verb: &str, target: &HostTarget<'_>, typed: &str) -> Option<String> {
    match target {
        HostTarget::Ambiguous(hosts) => {
            Some(format!("{verb}: {}", view::ambiguous_message(typed, hosts)))
        }
        HostTarget::Unknown if typed.contains('/') => Some(format!("{verb}: no such host")),
        _ => None,
    }
}

/// `host edit|rename|delete|duplicate` on a name that is only a team host: these verbs change
/// the personal list, so the refusal says what to do instead of a false "not found". An
/// ambiguous short name lists its holders as `host show` does. A personal host of the same
/// name wins, as everywhere.
pub(crate) fn shared_verb_text(verb: &str, target: &HostTarget<'_>, typed: &str) -> Option<String> {
    match target {
        HostTarget::Shared(h) => {
            let q = qualified_name(h);
            let action = format!("{verb} {q}");
            Some(match verb {
                "delete" => words::cant(
                    &action,
                    &format!("it is a shared host in {}", h.space_name),
                    &[&format!("Take it out of the space with sshub team unpublish {q}.")],
                ),
                "duplicate" => words::cant(
                    &action,
                    &format!("it is a shared host in {}", h.space_name),
                    &["Add your own host with sshub host add, then share it with sshub team publish."],
                ),
                _ => words::cant(
                    &action,
                    &format!("it is a shared host in {}", h.space_name),
                    &[&format!(
                        "Change your personal copy and publish it again with sshub team publish {} --space {}.",
                        h.name, h.space_name
                    )],
                ),
            })
        }
        HostTarget::Ambiguous(_) => unresolved_text(&format!("host {verb}"), target, typed),
        _ => None,
    }
}

fn shared_verb_refusal(ctx: &CliContext, verb: &str, name: &str) -> Option<String> {
    shared_verb_text(verb, &ctx.resolve_host(name, false), name)
}

/// What the list of shared hosts looks like in `list --format json`: a
/// personal record, or with `--team` a shared one carrying the `team` object.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ListItem {
    Personal(HostRecordJson),
    Shared(SharedShowJson),
}

pub(crate) fn list_items(
    personal: Vec<HostRecordJson>,
    shared: &[&SharedHost],
    team: bool,
) -> Vec<ListItem> {
    let mut items: Vec<ListItem> = personal.into_iter().map(ListItem::Personal).collect();
    if team {
        items.extend(shared.iter().map(|h| {
            ListItem::Shared(SharedShowJson {
                host: shared_record(h),
                team: team_json(h),
            })
        }));
    }
    items
}

/// `--tag` and `--group` on shared hosts: tags are a field, there is no group.
pub(crate) fn shared_in_filter(h: &SharedHost, tags: &[String], group: Option<&str>) -> bool {
    group.is_none() && tags.iter().all(|t| h.fields.tags.contains(t))
}

pub(crate) fn shared_matches_query(h: &SharedHost, query: &str) -> bool {
    let q = query.to_lowercase();
    let has = |s: &str| s.to_lowercase().contains(&q);
    has(&h.name)
        || has(&h.space_name)
        || has(&h.fields.address)
        || h.fields.label.as_deref().is_some_and(has)
        || h.fields.tags.iter().any(|t| has(t))
}

/// The `Team / <space>` sections: one header per space, one line per host with
/// a dim `team` marker. A name held twice is shown with who added it, as in
/// the ambiguity message, so the two can be told apart.
pub(crate) fn format_team_sections(hosts: &[&SharedHost], dim_on: bool) -> String {
    let mut sorted: Vec<&SharedHost> = hosts.to_vec();
    sorted.sort_by(|a, b| {
        (&a.space_name, &a.name, a.host_uid).cmp(&(&b.space_name, &b.name, b.host_uid))
    });
    let mut out = String::new();
    let mut space: Option<&str> = None;
    for h in &sorted {
        if space != Some(h.space_name.as_str()) {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&format!("Team / {}", h.space_name));
            space = Some(h.space_name.as_str());
        }
        // ponytail: quadratic count, a member's shared hosts number in the hundreds at most
        let twice = sorted.iter().filter(|o| o.name == h.name).count() > 1;
        let shown = if twice {
            let uid = sshub_sync_proto::uid::uid_hex(&h.host_uid);
            format!("{} ({}, by {})", h.name, &uid[..8], h.added_by)
        } else {
            h.name.clone()
        };
        out.push_str(&format!("\n  {shown}  {}", dim("team", dim_on)));
    }
    out
}

/// Personal names exactly as before, then the team sections after them.
pub(crate) fn plain_list(names: &[&str], shared: &[&SharedHost], dim_on: bool) -> String {
    let mut out = format_host_list_plain(names);
    let team = format_team_sections(shared, dim_on);
    if !team.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&team);
    }
    out
}

/// What a connect to a shared host does next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Go,
    /// Ask this one yes/no question on the terminal first.
    Ask(String),
    Refuse(String),
}

/// Network sharing on a team server asks on every run and never without a
/// terminal: the server was added by a teammate, not by this person.
pub(crate) fn share_net_gate(h: &SharedHost, tty: bool) -> Gate {
    if tty {
        Gate::Ask(words::share_net_question(
            &h.name,
            &h.space_name,
            &h.added_by,
        ))
    } else {
        Gate::Refuse(words::share_net_needs_terminal(&qualified_name(h)))
    }
}

/// The ssh argv of a connect to `h`, with the network share when asked for.
/// The pin options of `connect::argv` stay in the argv the share is added to.
/// `Err` is the refusal text (only the ssh transport can share).
pub(crate) fn shared_argv(h: &SharedHost, share_net: bool) -> Result<Vec<String>, String> {
    let mut argv = connect::argv(h);
    if share_net {
        if !add_share_net_args(&mut argv, crate::session::share_net::PERMIT_REMOTE_OPEN) {
            return Err(words::cant(
                &format!("connect to {}", qualified_name(h)),
                "sharing the network needs the ssh transport",
                &["Nothing was sent."],
            ));
        }
        eprintln!(
            "sshub: sharing this computer's network (web ports only) with {}: use the port ssh \
             reports as \"Allocated port N\" as socks5h://127.0.0.1:N on the server",
            h.name
        );
    }
    Ok(argv)
}

/// Only `Decision::Send` goes straight through; a first use asks one question
/// on a terminal and is refused without one.
pub(crate) fn connect_gate(h: &SharedHost, tty: bool) -> Gate {
    let action = format!("connect to {}", qualified_name(h));
    match connect::decide(h) {
        Decision::Send => Gate::Go,
        Decision::PromptFirstUse(p) if tty => {
            let fp = match p.fingerprint {
                None => "No saved fingerprint yet.".to_string(),
                Some(f) => format!(
                    "Fingerprint {} was saved by the person who added it.",
                    connect::fingerprint(&f)
                ),
            };
            Gate::Ask(format!(
                "Open {} in {}? It was added by {}. {fp} [y/N]",
                h.name, h.space_name, p.added_by
            ))
        }
        Decision::PromptFirstUse(_) => Gate::Refuse(words::cant(
            &action,
            "it has no saved fingerprint yet and there is no terminal to ask",
            &["Run it in a terminal."],
        )),
        Decision::PromptBinding(_) => Gate::Refuse(words::cant(
            &action,
            "the team changed where it points and needs your confirmation",
            &["Run it in a terminal."],
        )),
    }
}

fn ask_yes_no(question: &str) -> bool {
    use std::io::{BufRead, Write};
    eprint!("{question} ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).is_ok()
        && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// What a connect to a shared host asks, in order, or why it is refused up front. The network
/// share comes FIRST: it is the question that changes what the server can reach, and a
/// refusal without a terminal names it before anything else is asked.
pub(crate) fn connect_questions(
    h: &SharedHost,
    share_net: bool,
    tty: bool,
) -> Result<Vec<String>, String> {
    let mut questions = Vec::new();
    if share_net {
        match share_net_gate(h, tty) {
            Gate::Refuse(text) => return Err(text),
            Gate::Ask(question) => questions.push(question),
            Gate::Go => {}
        }
    }
    match connect_gate(h, tty) {
        Gate::Go => {}
        Gate::Refuse(text) => return Err(text),
        Gate::Ask(question) => questions.push(question),
    }
    Ok(questions)
}

/// `connect` to a shared host: through `team::connect` only. No askpass, no
/// stored secret, no remembered answer, no personal row, and the transcript
/// (when logging is on) goes under `logs/team/...`.
fn connect_shared(ctx: &CliContext, h: &SharedHost, share_net: bool) -> Result<i32> {
    let q = qualified_name(h);
    let questions = match connect_questions(h, share_net, io::stdin().is_terminal()) {
        Ok(questions) => questions,
        Err(text) => {
            eprintln!("{text}");
            return Ok(1);
        }
    };
    for question in questions {
        if !ask_yes_no(&question) {
            eprintln!(
                "{}",
                words::cant(
                    &format!("connect to {q}"),
                    "you did not confirm it",
                    &["Nothing was sent."]
                )
            );
            return Ok(1);
        }
    }
    let mut argv = match shared_argv(h, share_net) {
        Ok(argv) => argv,
        Err(text) => {
            eprintln!("{text}");
            return Ok(1);
        }
    };

    let mut log_path: Option<String> = None;
    if ctx.config.session_logging.enabled && h.fields.transport.as_deref() != Some("mosh") {
        match allocate_team_log_path(
            ctx.profile.session_log_base(),
            &h.team,
            &h.share,
            &h.host_uid,
        ) {
            Ok(path) => {
                if let Some(wrapped) = wrap_script_command(&path, &argv) {
                    argv = wrapped;
                    log_path = Some(path.parent().unwrap_or(&path).display().to_string());
                } else {
                    eprintln!(
                        "sshub: warning: session logging requested but script(1) unavailable; continuing without transcript"
                    );
                }
            }
            Err(e) => eprintln!("sshub: warning: session logging unavailable: {e:#}"),
        }
    }

    let via = h.fields.proxy_jump.as_deref().unwrap_or("direct");
    let username = h.fields.username.as_deref();
    let program = argv.first().context("empty connect argv")?;
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..]);
    cmd.stdin(Stdio::inherit());
    cmd.stdout(Stdio::inherit());
    cmd.stderr(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(child) => {
            let _ = ctx.store.log_auth_event(
                &q,
                username,
                via,
                "launched",
                "cli connect",
                log_path.as_deref(),
            );
            child
        }
        Err(e) => {
            let msg = format!("spawn failed: {e:#}");
            let _ = ctx
                .store
                .log_auth_event(&q, username, via, "fail", &msg, None);
            eprintln!("sshub: {msg}");
            return Ok(1);
        }
    };
    let status = child.wait().context("wait connect child")?;
    Ok(status.code().unwrap_or(1))
}

/// A ProxyJump that is not valid hops is never stored: the same message the
/// host form and connect give.
fn refuse_bad_jump(jump: Option<&str>) -> Result<()> {
    if let Some(problem) = jump.and_then(crate::map::hops::jump_problem) {
        bail!("{problem}");
    }
    Ok(())
}

/// An address or login outside the host-name allowlist is never stored: it
/// would reach an ssh argv or a `ProxyJump` helper shell.
fn refuse_bad_destination(address: &str, username: Option<&str>) -> Result<()> {
    // A leading `-` has its own, more precise refusal in the store.
    if address.starts_with('-') || username.is_some_and(|u| u.starts_with('-')) {
        return Ok(());
    }
    if let Some(problem) = crate::ssh::destination_problem(address, username) {
        bail!("{problem}");
    }
    Ok(())
}

fn cmd_add(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let spec = HostAddSpec::parse(args)?;
    let unique_name = ctx.store.unique_host_name(&spec.name, None)?;
    if unique_name != spec.name {
        eprintln!("sshub: name '{}' taken, using '{}'", spec.name, unique_name);
    }

    let identity_id = spec
        .identity
        .as_deref()
        .map(|n| ctx.identity_by_name(n))
        .transpose()?
        .map(|i| i.id);

    refuse_bad_jump(spec.proxy_jump.as_deref())?;
    refuse_bad_destination(&spec.address, spec.username.as_deref())?;
    let group_ids = resolve_group_ids(ctx, &spec.groups)?;

    let created = ctx.store.create_host(&NewHost {
        name: unique_name.clone(),
        label: spec.label,
        address: spec.address,
        port: spec.port,
        group_id: group_ids.first().copied(),
        identity_id,
        os_icon: spec.os_icon,
        tags: spec.tags,
        notes: spec.notes,
        proxy_jump: spec.proxy_jump,
        forward_agent: spec.forward_agent,
        remote_command: spec.remote_command,
        source: HostSource::Launcher,
        has_password: spec.password.is_some(),
        secret_lookup: spec.secret_lookup,
        username: spec.username,
        session_logging: spec.session_logging,
        ping: spec.ping,
        transport: spec.transport,
    })?;

    ctx.store.set_host_groups(created.id, &group_ids)?;

    // The host exists either way; a password that could not be stored (or replicated) is reported AND fails the
    // command, so a script never mistakes a host without its password for a complete add.
    let mut password_failed = false;
    if let Some(pw) = spec.password {
        if let Err(e) = ctx
            .password_store()
            // personal-only: keyring entry of a personal row
            .set(&crate::credentials::host_key(created.personal_id()), &pw)
        {
            eprintln!("sshub: storing password failed: {e:#}");
            password_failed = true;
        }
    }

    if spec.favorite {
        let fav_id = ctx.store.favorites_group_id()?;
        ctx.store.add_host_to_group(created.id, fav_id)?;
    }

    ctx.reload_hosts()?;
    println!("{}", created.name);
    Ok(i32::from(password_failed))
}

fn cmd_edit(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let patch = HostEditPatch::parse(args)?;
    let name = patch.name.clone();
    if let Some(text) = shared_verb_refusal(ctx, "edit", &name) {
        eprintln!("{text}");
        return Ok(1);
    }

    let needs_materialize = patch.needs_materialize();
    let metadata_only = patch.metadata_only();

    if needs_materialize && ctx.host_by_name(&name)?.managed().is_none() {
        let materialized =
            materialize_ssh_config_host(&ctx.resolver, &ctx.store, ctx.metadata.as_ref(), &name)?;
        if !materialized {
            bail!("host '{name}' could not be materialized");
        }
        ctx.reload_hosts()?;
    }

    let entry = ctx.host_by_name(&name)?.clone();

    if metadata_only {
        return apply_metadata_edit(ctx, &entry, &patch);
    }

    let managed = entry
        .managed()
        .ok_or_else(|| anyhow::anyhow!("host '{name}' has no managed row for connection edits"))?
        .clone();

    if managed.source == HostSource::SshConfig && patch.changes_connection_fields() {
        bail!("connection fields are read-only for ssh_config hosts");
    }

    if patch.set_address.is_some() || patch.set_username.is_some() {
        let address = patch.set_address.as_deref().unwrap_or(&managed.address);
        let username = match &patch.set_username {
            Some(v) => v.as_deref(),
            None => managed.username.as_deref(),
        };
        refuse_bad_destination(address, username)?;
    }

    let mut update = HostUpdate::default();

    if let Some(v) = patch.set_label {
        update.label = Some(v);
    }
    if let Some(ref v) = patch.set_name {
        update.name = Some(v.clone());
    }
    if let Some(v) = patch.set_address {
        update.address = Some(v);
    }
    if patch.clear_port {
        update.port = Some(None);
    } else if let Some(v) = patch.set_port {
        update.port = Some(Some(v));
    }
    if let Some(v) = patch.set_username {
        update.username = Some(v);
    }
    if patch.clear_username {
        update.username = Some(None);
    }
    if let Some(v) = patch.set_tags {
        update.tags = Some(v);
    }
    if let Some(v) = patch.set_notes {
        update.notes = Some(v);
    }
    if patch.clear_notes {
        update.notes = Some(None);
    }
    if let Some(v) = patch.set_environment {
        update.environment = Some(v);
    }
    if patch.clear_environment {
        update.environment = Some(None);
    }
    if let Some(v) = patch.set_proxy_jump {
        refuse_bad_jump(v.as_deref())?;
        update.proxy_jump = Some(v);
    }
    if patch.clear_proxy_jump {
        update.proxy_jump = Some(None);
    }
    if let Some(v) = patch.set_remote_command {
        update.remote_command = Some(v);
    }
    if patch.clear_remote_command {
        update.remote_command = Some(None);
    }
    if patch.clear_forward_agent {
        update.forward_agent = Some(None);
    } else if let Some(v) = patch.set_forward_agent {
        update.forward_agent = Some(Some(v));
    }
    if let Some(v) = patch.set_os_icon {
        update.os_icon = Some(v);
    }
    if patch.clear_os_icon {
        update.os_icon = Some(None);
    }
    if let Some(v) = patch.set_session_logging {
        update.session_logging = Some(v);
    }
    if let Some(v) = patch.set_ping {
        update.ping = Some(v);
    }
    if patch.clear_transport {
        update.transport = Some(None);
    } else if let Some(v) = patch.set_transport {
        update.transport = Some(Some(v));
    }
    if let Some(v) = patch.favorite {
        update.favorite = Some(v);
    }
    if let Some(v) = patch.set_identity {
        let identity = ctx.identity_by_name(&v)?;
        update.identity_id = Some(Some(identity.id));
    }
    if patch.clear_identity {
        update.identity_id = Some(None);
    }
    if let Some(v) = patch.set_has_password {
        update.has_password = Some(v);
    }
    if let Some(v) = patch.set_secret_lookup {
        update.secret_lookup = Some(Some(v));
    }
    if patch.clear_secret_lookup {
        update.secret_lookup = Some(None);
    }

    let saved_name = patch
        .set_name
        .clone()
        .unwrap_or_else(|| managed.name.clone());

    if let Some(ref new_name) = patch.set_name {
        let unique = ctx.store.unique_host_name(new_name, Some(managed.id))?;
        if unique != *new_name {
            eprintln!("sshub: name taken, using '{unique}'");
            update.name = Some(unique);
        } else {
            update.name = Some(unique);
        }
    }

    ctx.store.update_host(managed.id, &update)?;

    if let Some(groups) = patch.set_groups {
        let group_ids = resolve_group_ids(ctx, &groups)?;
        ctx.store.set_host_groups(managed.id, &group_ids)?;
    }

    let mut password_failed = false;
    if let Some(pw) = patch.password {
        if let Err(e) = ctx
            .password_store()
            // personal-only: keyring entry of a personal row
            .set(&crate::credentials::host_key(managed.personal_id()), &pw)
        {
            eprintln!("sshub: storing password failed: {e:#}");
            password_failed = true;
        }
    } else if patch.clear_password {
        let _ = ctx
            .password_store()
            // personal-only: keyring entry of a personal row
            .delete(&crate::credentials::host_key(managed.personal_id()));
    }

    ctx.reload_hosts()?;
    let out_name = update.name.as_deref().unwrap_or(saved_name.as_str());
    println!("{out_name}");
    Ok(i32::from(password_failed))
}

fn apply_metadata_edit(
    ctx: &mut CliContext,
    entry: &crate::app::HostEntry,
    patch: &HostEditPatch,
) -> Result<i32> {
    let host_name = entry.name().to_string();

    if let Some(managed) = entry.managed() {
        let id = managed.id;
        let mut update = HostUpdate::default();
        if let Some(v) = patch.set_tags.clone() {
            update.tags = Some(v);
        }
        if let Some(v) = patch.set_notes.clone() {
            update.notes = Some(v);
        }
        if patch.clear_notes {
            update.notes = Some(None);
        }
        if let Some(v) = patch.set_environment.clone() {
            update.environment = Some(v);
        }
        if patch.clear_environment {
            update.environment = Some(None);
        }
        if let Some(v) = patch.set_session_logging {
            update.session_logging = Some(v);
        }
        if let Some(v) = patch.set_ping {
            update.ping = Some(v);
        }
        if let Some(v) = patch.favorite {
            update.favorite = Some(v);
        }
        if let Some(v) = patch.set_label.clone() {
            update.label = Some(v);
        }
        if patch.clear_transport {
            update.transport = Some(None);
        } else if let Some(v) = patch.set_transport {
            update.transport = Some(Some(v));
        }
        ctx.store.update_host(id, &update)?;
        if let Some(groups) = patch.set_groups.clone() {
            let group_ids = resolve_group_ids(ctx, &groups)?;
            ctx.store.set_host_groups(id, &group_ids)?;
        }
        if let Some(v) = patch.set_identity.clone() {
            let identity = ctx.identity_by_name(&v)?;
            ctx.store.update_host(
                id,
                &HostUpdate {
                    identity_id: Some(Some(identity.id)),
                    ..Default::default()
                },
            )?;
        }
        ctx.reload_hosts()?;
        println!("{host_name}");
        return Ok(0);
    }

    let favorite = patch.favorite.unwrap_or(entry.favorite());
    let meta = HostMetadata {
        host_name: host_name.clone(),
        tags: patch
            .set_tags
            .clone()
            .unwrap_or_else(|| entry.tags().to_vec()),
        description: if patch.clear_notes {
            None
        } else {
            patch
                .set_notes
                .clone()
                .flatten()
                .or_else(|| entry.description().map(str::to_string))
        },
        environment: if patch.clear_environment {
            None
        } else {
            patch
                .set_environment
                .clone()
                .flatten()
                .or_else(|| entry.environment().map(str::to_string))
        },
        favorite,
        last_connected: entry.last_connected(),
        session_logging: patch
            .set_session_logging
            .unwrap_or(entry.session_logging_override()),
        ping: patch.set_ping.unwrap_or(entry.ping_override()),
        transport: patch.set_transport.unwrap_or(entry.session_transport()),
    };
    ctx.metadata.upsert(&meta)?;
    ctx.reload_hosts()?;
    println!("{host_name}");
    Ok(0)
}

fn cmd_rename(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let strict = parse::take_flag(&mut args, "--strict");
    let name = parse::take_opt(&mut args, "--name")
        .ok_or_else(|| anyhow::anyhow!("rename requires --name"))?;
    let new_name = parse::take_opt(&mut args, "--new-name")
        .ok_or_else(|| anyhow::anyhow!("rename requires --new-name"))?;
    if let Some(text) = shared_verb_refusal(ctx, "rename", &name) {
        eprintln!("{text}");
        return Ok(1);
    }

    let managed = ctx.managed_host_by_name(&name)?.clone();
    if managed.source != HostSource::Launcher {
        bail!("only launcher hosts can be renamed");
    }

    let target = if strict {
        if ctx.store.get_host_by_name(&new_name)?.is_some() {
            bail!("host name '{new_name}' already exists");
        }
        new_name.clone()
    } else {
        ctx.store.unique_host_name(&new_name, Some(managed.id))?
    };

    ctx.store.update_host(
        managed.id,
        &HostUpdate {
            name: Some(target.clone()),
            ..Default::default()
        },
    )?;
    ctx.reload_hosts()?;
    println!("{target}");
    Ok(0)
}

fn cmd_delete(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    if !parse::take_flag(&mut args, "--yes") {
        eprintln!("sshub: delete requires --yes");
        return Ok(1);
    }
    let name = parse::take_opt(&mut args, "--name")
        .ok_or_else(|| anyhow::anyhow!("delete requires --name"))?;
    if let Some(text) = shared_verb_refusal(ctx, "delete", &name) {
        eprintln!("{text}");
        return Ok(1);
    }

    let managed = ctx.managed_host_by_name(&name)?;
    match ctx.store.delete_host(managed.id)? {
        DeleteHostOutcome::Deleted => {
            if let Err(err) = ctx
                .password_store()
                // personal-only: keyring entry of a personal row
                .delete(&crate::credentials::host_key(managed.personal_id()))
            {
                eprintln!("warning: host deleted but credential cleanup failed: {err}");
            }
            ctx.reload_hosts()?;
            Ok(0)
        }
        DeleteHostOutcome::NotFound => {
            eprintln!("sshub: host not found");
            Ok(1)
        }
        DeleteHostOutcome::NotLauncher => {
            eprintln!("sshub: only launcher-managed hosts can be deleted");
            Ok(2)
        }
    }
}

fn cmd_duplicate(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let mut args = args.to_vec();
    let fmt = parse::parse_format(&args).map_err(anyhow::Error::msg)?;
    let name = parse::take_opt(&mut args, "--name")
        .ok_or_else(|| anyhow::anyhow!("duplicate requires --name"))?;
    let new_name = parse::take_opt(&mut args, "--new-name");
    if let Some(text) = shared_verb_refusal(ctx, "duplicate", &name) {
        eprintln!("{text}");
        return Ok(1);
    }

    let entry = ctx.host_by_name(&name)?.clone();
    let copy_name = match &entry {
        crate::app::HostEntry::Managed(m) => {
            if let Some(requested) = new_name {
                let unique = ctx.store.unique_host_name(&requested, None)?;
                let copy = ctx.store.duplicate_host(m.id)?.context("host not found")?;
                if unique != copy.name {
                    ctx.store.update_host(
                        copy.id,
                        &HostUpdate {
                            name: Some(unique.clone()),
                            ..Default::default()
                        },
                    )?;
                    unique
                } else {
                    copy.name
                }
            } else {
                ctx.store
                    .duplicate_host(m.id)?
                    .context("host not found")?
                    .name
            }
        }
        crate::app::HostEntry::Legacy { host, meta } => {
            if let Some(requested) = new_name {
                let mut h = host.clone();
                h.name = requested.clone();
                let mut m = meta.clone();
                m.host_name = requested.clone();
                duplicate_legacy_to_launcher(&ctx.store, &h, &m)?
            } else {
                duplicate_legacy_to_launcher(&ctx.store, host, meta)?
            }
        }
    };

    ctx.reload_hosts()?;
    let record = host_record_json(ctx.host_by_name(&copy_name)?, &ctx.store);
    match fmt {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&record)?),
        OutputFormat::Plain => println!("{}", record.name),
    }
    Ok(0)
}

fn resolve_group_ids(ctx: &CliContext, names: &[String]) -> Result<Vec<i64>> {
    names
        .iter()
        .map(|n| ctx.group_by_name(n).map(|g| g.id))
        .collect()
}

struct HostAddSpec {
    name: String,
    address: String,
    port: Option<u16>,
    label: Option<String>,
    groups: Vec<String>,
    identity: Option<String>,
    username: Option<String>,
    tags: Vec<String>,
    notes: Option<String>,
    proxy_jump: Option<String>,
    forward_agent: Option<bool>,
    remote_command: Option<String>,
    transport: Option<SessionTransport>,
    session_logging: crate::session_log::SessionLoggingOverride,
    ping: crate::session_log::SessionLoggingOverride,
    os_icon: Option<String>,
    favorite: bool,
    password: Option<String>,
    secret_lookup: Option<String>,
}

impl HostAddSpec {
    fn parse(args: &[String]) -> Result<Self> {
        let mut args = args.to_vec();
        let name = parse::take_opt(&mut args, "--name")
            .ok_or_else(|| anyhow::anyhow!("add requires --name"))?;
        let address = parse::take_opt(&mut args, "--address")
            .ok_or_else(|| anyhow::anyhow!("add requires --address"))?;
        let port = parse::take_opt(&mut args, "--port")
            .map(|p| {
                p.parse::<u16>()
                    .map_err(|_| anyhow::anyhow!("invalid --port"))
                    .and_then(|v| {
                        (v > 0)
                            .then_some(v)
                            .ok_or_else(|| anyhow::anyhow!("invalid --port"))
                    })
            })
            .transpose()?;
        let label = parse::take_opt(&mut args, "--label").and_then(|s| optional_field(&s));
        let groups = parse::take_all(&mut args, "--group");
        let identity = parse::take_opt(&mut args, "--identity");
        let username = parse::take_opt(&mut args, "--username").and_then(|s| optional_field(&s));
        let tags = parse::take_opt(&mut args, "--tags")
            .map(|t| parse_tags(&t))
            .unwrap_or_default();
        let notes = parse::take_opt(&mut args, "--notes").and_then(|s| optional_field(&s));
        let proxy_jump =
            parse::take_opt(&mut args, "--proxy-jump").and_then(|s| optional_field(&s));
        let forward_agent = if parse::take_flag(&mut args, "--no-forward-agent") {
            Some(false)
        } else if parse::take_flag(&mut args, "--forward-agent") {
            Some(true)
        } else {
            None
        };
        let remote_command =
            parse::take_opt(&mut args, "--remote-command").and_then(|s| optional_field(&s));
        let transport = parse::take_opt(&mut args, "--transport").and_then(|s| parse_transport(&s));
        let session_logging = parse::take_opt(&mut args, "--session-log")
            .and_then(|s| parse_session_logging(&s))
            .unwrap_or(crate::session_log::SessionLoggingOverride::Inherit);
        let ping = parse::take_opt(&mut args, "--ping")
            .map(|s| parse_session_logging(&s).ok_or_else(|| anyhow::anyhow!("invalid --ping")))
            .transpose()?
            .unwrap_or_default();
        let os_icon = parse::take_opt(&mut args, "--os-icon").and_then(|s| optional_field(&s));
        let favorite = parse::take_flag(&mut args, "--favorite");
        let secret_lookup = parse::take_opt(&mut args, "--secret-lookup")
            .map(|s| valid_secret_lookup("--secret-lookup", &s));
        let password = if parse::take_flag(&mut args, "--password-stdin") {
            Some(read_password_stdin()?)
        } else {
            None
        };
        Ok(Self {
            name,
            address,
            port,
            label,
            groups,
            identity,
            username,
            tags,
            notes,
            proxy_jump,
            forward_agent,
            remote_command,
            transport,
            session_logging,
            ping,
            os_icon,
            favorite,
            password,
            secret_lookup,
        })
    }
}

struct HostEditPatch {
    name: String,
    set_label: Option<Option<String>>,
    set_name: Option<String>,
    set_address: Option<String>,
    set_port: Option<u16>,
    clear_port: bool,
    set_username: Option<Option<String>>,
    clear_username: bool,
    set_tags: Option<Vec<String>>,
    set_notes: Option<Option<String>>,
    clear_notes: bool,
    set_environment: Option<Option<String>>,
    clear_environment: bool,
    set_proxy_jump: Option<Option<String>>,
    clear_proxy_jump: bool,
    set_remote_command: Option<Option<String>>,
    clear_remote_command: bool,
    set_forward_agent: Option<bool>,
    clear_forward_agent: bool,
    set_os_icon: Option<Option<String>>,
    clear_os_icon: bool,
    set_session_logging: Option<crate::session_log::SessionLoggingOverride>,
    set_ping: Option<crate::session_log::SessionLoggingOverride>,
    set_transport: Option<SessionTransport>,
    clear_transport: bool,
    favorite: Option<bool>,
    set_identity: Option<String>,
    clear_identity: bool,
    set_groups: Option<Vec<String>>,
    set_has_password: Option<bool>,
    password: Option<String>,
    clear_password: bool,
    set_secret_lookup: Option<String>,
    clear_secret_lookup: bool,
}

impl HostEditPatch {
    fn parse(args: &[String]) -> Result<Self> {
        let mut args = args.to_vec();
        let name = parse::take_opt(&mut args, "--name")
            .ok_or_else(|| anyhow::anyhow!("edit requires --name"))?;

        let mut patch = Self {
            name,
            set_label: None,
            set_name: None,
            set_address: None,
            set_port: None,
            clear_port: false,
            set_username: None,
            clear_username: false,
            set_tags: None,
            set_notes: None,
            clear_notes: false,
            set_environment: None,
            clear_environment: false,
            set_proxy_jump: None,
            clear_proxy_jump: false,
            set_remote_command: None,
            clear_remote_command: false,
            set_forward_agent: None,
            clear_forward_agent: false,
            set_os_icon: None,
            clear_os_icon: false,
            set_session_logging: None,
            set_ping: None,
            clear_transport: false,
            set_transport: None,
            favorite: None,
            set_identity: None,
            clear_identity: false,
            set_groups: None,
            set_has_password: None,
            password: None,
            clear_password: false,
            set_secret_lookup: None,
            clear_secret_lookup: false,
        };

        if let Some(v) = parse::take_opt(&mut args, "--set-label") {
            patch.set_label = Some(optional_field(&v));
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-name") {
            patch.set_name = Some(v);
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-address") {
            patch.set_address = Some(v);
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-port") {
            patch.set_port = Some(v.parse().context("invalid --set-port")?);
        }
        patch.clear_port = parse::take_flag(&mut args, "--clear-port");
        if let Some(v) = parse::take_opt(&mut args, "--set-username") {
            patch.set_username = Some(optional_field(&v));
        }
        patch.clear_username = parse::take_flag(&mut args, "--clear-username");
        if let Some(v) = parse::take_opt(&mut args, "--set-tags") {
            patch.set_tags = Some(parse_tags(&v));
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-notes") {
            patch.set_notes = Some(optional_field(&v));
        }
        patch.clear_notes = parse::take_flag(&mut args, "--clear-notes");
        if let Some(v) = parse::take_opt(&mut args, "--set-environment") {
            patch.set_environment = Some(optional_field(&v));
        }
        patch.clear_environment = parse::take_flag(&mut args, "--clear-environment");
        if let Some(v) = parse::take_opt(&mut args, "--set-proxy-jump") {
            patch.set_proxy_jump = Some(optional_field(&v));
        }
        patch.clear_proxy_jump = parse::take_flag(&mut args, "--clear-proxy-jump");
        if let Some(v) = parse::take_opt(&mut args, "--set-remote-command") {
            patch.set_remote_command = Some(optional_field(&v));
        }
        patch.clear_remote_command = parse::take_flag(&mut args, "--clear-remote-command");
        if parse::take_flag(&mut args, "--set-forward-agent") {
            patch.set_forward_agent = Some(true);
        }
        if parse::take_flag(&mut args, "--no-forward-agent") {
            patch.set_forward_agent = Some(false);
        }
        patch.clear_forward_agent = parse::take_flag(&mut args, "--clear-forward-agent");
        if let Some(v) = parse::take_opt(&mut args, "--set-os-icon") {
            patch.set_os_icon = Some(optional_field(&v));
        }
        patch.clear_os_icon = parse::take_flag(&mut args, "--clear-os-icon");
        if let Some(v) = parse::take_opt(&mut args, "--set-session-log") {
            patch.set_session_logging = Some(
                parse_session_logging(&v)
                    .ok_or_else(|| anyhow::anyhow!("invalid --set-session-log"))?,
            );
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-ping") {
            patch.set_ping = Some(
                parse_session_logging(&v).ok_or_else(|| anyhow::anyhow!("invalid --set-ping"))?,
            );
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-transport") {
            patch.set_transport = Some(
                parse_transport(&v).ok_or_else(|| anyhow::anyhow!("invalid --set-transport"))?,
            );
        }
        patch.clear_transport = parse::take_flag(&mut args, "--clear-transport");
        if parse::take_flag(&mut args, "--favorite") {
            patch.favorite = Some(true);
        }
        if parse::take_flag(&mut args, "--no-favorite") {
            patch.favorite = Some(false);
        }
        if let Some(v) = parse::take_opt(&mut args, "--set-identity") {
            patch.set_identity = Some(v);
        }
        patch.clear_identity = parse::take_flag(&mut args, "--clear-identity");
        let groups = parse::take_all(&mut args, "--set-group");
        if !groups.is_empty() {
            patch.set_groups = Some(groups);
        }
        if parse::take_flag(&mut args, "--set-password-stdin") {
            patch.password = Some(read_password_stdin()?);
            patch.set_has_password = Some(true);
        }
        patch.clear_password = parse::take_flag(&mut args, "--clear-password");
        patch.set_secret_lookup = parse::take_opt(&mut args, "--set-secret-lookup")
            .map(|s| valid_secret_lookup("--set-secret-lookup", &s));
        patch.clear_secret_lookup = parse::take_flag(&mut args, "--clear-secret-lookup");

        if !patch.has_any_patch() {
            bail!("edit requires at least one --set-* flag");
        }
        Ok(patch)
    }

    fn has_any_patch(&self) -> bool {
        self.set_label.is_some()
            || self.set_name.is_some()
            || self.set_address.is_some()
            || self.set_port.is_some()
            || self.clear_port
            || self.set_username.is_some()
            || self.clear_username
            || self.set_tags.is_some()
            || self.set_notes.is_some()
            || self.clear_notes
            || self.set_environment.is_some()
            || self.clear_environment
            || self.set_proxy_jump.is_some()
            || self.clear_proxy_jump
            || self.set_remote_command.is_some()
            || self.clear_remote_command
            || self.set_forward_agent.is_some()
            || self.clear_forward_agent
            || self.set_os_icon.is_some()
            || self.clear_os_icon
            || self.set_session_logging.is_some()
            || self.set_ping.is_some()
            || self.set_transport.is_some()
            || self.clear_transport
            || self.favorite.is_some()
            || self.set_identity.is_some()
            || self.clear_identity
            || self.set_groups.is_some()
            || self.password.is_some()
            || self.clear_password
            || self.set_secret_lookup.is_some()
            || self.clear_secret_lookup
    }

    fn needs_materialize(&self) -> bool {
        self.changes_connection_fields()
            || self.set_groups.is_some()
            || self.set_identity.is_some()
            || self.clear_identity
            || self.set_label.is_some()
            || self.touches_managed_fields()
    }

    fn metadata_only(&self) -> bool {
        !self.changes_connection_fields()
            && self.set_groups.is_none()
            && self.set_identity.is_none()
            && !self.clear_identity
            && self.password.is_none()
            && !self.clear_password
            && self.set_label.is_none()
            && !self.touches_managed_fields()
    }

    /// Managed-row fields that `apply_metadata_edit` does not handle, so an edit
    /// touching them must route through the full-edit path (and materialize a
    /// legacy host first). Kept out of `changes_connection_fields` so they do
    /// not trip the ssh_config connection-field read-only guard.
    fn touches_managed_fields(&self) -> bool {
        self.set_username.is_some()
            || self.clear_username
            || self.set_os_icon.is_some()
            || self.clear_os_icon
            || self.set_secret_lookup.is_some()
            || self.clear_secret_lookup
    }

    fn changes_connection_fields(&self) -> bool {
        self.set_name.is_some()
            || self.set_address.is_some()
            || self.set_port.is_some()
            || self.clear_port
            || self.set_proxy_jump.is_some()
            || self.clear_proxy_jump
            || self.set_forward_agent.is_some()
            || self.clear_forward_agent
            || self.set_remote_command.is_some()
            || self.clear_remote_command
    }
}

fn read_password_stdin() -> Result<String> {
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .context("read password from stdin")?;
    Ok(buf.trim_end_matches(['\r', '\n']).to_string())
}

/// A `--secret-lookup` value, trimmed; a malformed one is a usage error.
fn valid_secret_lookup(flag: &str, raw: &str) -> String {
    let spec = raw.trim();
    if let Err(e) = crate::credentials::parse_secret_lookup(spec) {
        host_usage(&format!("invalid {flag}: {e}"));
    }
    spec.to_string()
}

fn host_usage(msg: &str) -> ! {
    eprintln!("sshub: {msg}");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(args: &[&str]) -> HostEditPatch {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        HostEditPatch::parse(&v).unwrap()
    }

    #[test]
    fn username_only_edit_routes_through_full_path() {
        // Regression: --set-username alone must NOT be treated as metadata-only
        // (apply_metadata_edit drops it); it must route to the full-edit path
        // and materialize a legacy host first.
        let p = patch(&["--name", "h", "--set-username", "bob"]);
        assert!(!p.metadata_only());
        assert!(p.needs_materialize());
    }

    #[test]
    fn os_icon_only_edit_routes_through_full_path() {
        let p = patch(&["--name", "h", "--set-os-icon", "linux"]);
        assert!(!p.metadata_only());
        assert!(p.needs_materialize());
    }

    #[test]
    fn clear_username_only_edit_routes_through_full_path() {
        let p = patch(&["--name", "h", "--clear-username"]);
        assert!(!p.metadata_only());
        assert!(p.needs_materialize());
    }

    #[test]
    fn tags_only_edit_stays_metadata_only() {
        let p = patch(&["--name", "h", "--set-tags", "a,b"]);
        assert!(p.metadata_only());
    }
}
