//! Dispatch side of `sshub team`: help, completions, `main.rs` arm, and the
//! consumers that stay off for team servers.

use crate::cli::completions::{render_bash, render_fish, render_zsh};
use crate::cli::context::tests::bootstrapped;
use crate::cli::help::team_help_text;
use crate::cli::team_cmd::{is_team_command, VERBS};
use crate::team::words;

const MAIN_RS: &str = include_str!("../../../main.rs");
const TEAM_MOD_RS: &str = include_str!("../../../cli/team_cmd/mod.rs");
const HELP_RS: &str = include_str!("../../../cli/help.rs");
const TRANSFER_RS: &str = include_str!("../../../cli/transfer.rs");
const TUNNEL_RS: &str = include_str!("../../../cli/tunnel.rs");
const SFTP_RS: &str = include_str!("../../../cli/sftp.rs");

/// Hub processes are forced commands: users never see them.
const HUB_PROCESSES: &[&str] = &[
    "team-hub",
    "team-serve",
    "team-goodbye",
    "team-claim-serve",
    "team-forge",
];

#[test]
fn cli_help_lists_team_verbs() {
    let text = team_help_text();
    for verb in VERBS {
        assert!(text.contains(verb), "help misses verb {verb}");
    }
    for needle in [
        "--propose",
        "--confirm",
        "--cancel",
        "--json",
        "--team",
        "space create",
        "space copy",
        "recovery new",
        "recovery use",
        "recovery replace",
    ] {
        assert!(text.contains(needle), "help misses {needle}");
    }
    // The verb names `export-roster` and `hub-rekey` are the command words
    // themselves; everything else must be plain user words.
    let mut prose = text.clone();
    for verb in VERBS {
        prose = prose.replace(verb, "");
    }
    assert_eq!(words::is_clean(&prose), Ok(()));
    for name in HUB_PROCESSES {
        assert!(!text.contains(name), "team help shows {name}");
    }
    // The binding sync-now usage line, in the per-command help.
    let line =
        "sshub [--profile NAME] sync-now [<device>] [--team <id|name>] [--format plain|json]";
    assert!(HELP_RS.contains(line));
    assert!(HELP_RS.contains("--team takes a team id (16 hex characters) or a team name"));
}

#[test]
fn team_verbs_headless_dispatch() {
    for cmd in [
        "team",
        "team-hub",
        "team-serve",
        "team-goodbye",
        "team-claim-serve",
    ] {
        assert!(is_team_command(cmd), "{cmd} must dispatch headless");
    }
    for cmd in ["host", "sync-now", "teams", "team-", "tunnel", ""] {
        assert!(!is_team_command(cmd), "{cmd} is not a team command");
    }
    #[cfg(not(feature = "team-test-forger"))]
    assert!(!is_team_command("team-forge"));
    #[cfg(feature = "team-test-forger")]
    assert!(is_team_command("team-forge"));
    // The arm in main.rs sits before the TUI and CliContext paths.
    let arm = MAIN_RS
        .find("sshub::cli::team_cmd::is_team_command(c)")
        .expect("main.rs has the team arm");
    let run = MAIN_RS
        .find("sshub::cli::team_cmd::run(cmd, &args[1..], || resolve_cli_profile(&startup))")
        .expect("main.rs runs team_cmd::run");
    let cli = MAIN_RS.find("sshub::cli::is_subcommand(cmd)").unwrap();
    let tui = MAIN_RS.find("sshub::run_with(startup)").unwrap();
    assert!(arm < run && run < cli && cli < tui);
}

#[test]
fn team_serve_flag_routes_to_one_parser() {
    assert!(is_team_command("team-serve"));
    // `--device` and `--invite` are both parsed inside `hub::main_serve`: the
    // dispatcher has exactly one call into it and passes the raw arguments.
    assert_eq!(TEAM_MOD_RS.matches("main_serve(").count(), 1);
    assert!(TEAM_MOD_RS.contains("\"team-serve\" => crate::team::hub::main_serve(paths, args)"));
    assert!(!TEAM_MOD_RS.contains("\"--device\""));
    assert!(!TEAM_MOD_RS.contains("\"--invite\""));
}

#[test]
fn completions_never_list_hub_processes() {
    let hosts = vec!["alpha".to_string()];
    for (shell, script) in [
        ("bash", render_bash(&hosts)),
        ("zsh", render_zsh(&hosts)),
        ("fish", render_fish(&hosts)),
    ] {
        for name in HUB_PROCESSES {
            assert!(!script.contains(name), "{shell} lists {name}");
        }
        for verb in VERBS {
            assert!(script.contains(verb), "{shell} misses team verb {verb}");
        }
        assert!(script.contains("team"), "{shell} misses team");
        let team_flag = if shell == "fish" { "-l team" } else { "--team" };
        assert!(script.contains(team_flag), "{shell} misses the team option");
    }
    assert!(!HELP_RS.contains("team-serve"));
    assert!(!HELP_RS.contains("team-claim-serve"));
}

#[cfg(not(feature = "team-test-forger"))]
#[test]
fn forger_command_absent_by_default() {
    assert!(!is_team_command("team-forge"));
    assert!(!render_bash(&[]).contains("team-forge"));
}

#[test]
fn transfer_refuses_shared_host_text() {
    let text = crate::cli::transfer::transfer_refusal("team-web");
    assert!(text.starts_with(
        "Can't transfer team-web: it is a team server and transfer copies passwords."
    ));
    assert!(text.contains("Nothing was changed."));
    assert_eq!(words::is_clean(&text), Ok(()));
    // Transfer resolves the typed name through the team view before it looks
    // at the personal store: the refusal comes first.
    let guard = TRANSFER_RS.find("transfer_refusal(&name)").unwrap();
    let lookup = TRANSFER_RS.find("ctx.managed_host_by_name(&name)").unwrap();
    assert!(guard < lookup);
}

#[test]
fn export_has_no_team_block() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = bootstrapped(dir.path(), &["alpha", "beta"]);
    let text = crate::ssh::render_launcher_hosts(&ctx.store).unwrap();
    assert!(text.contains("alpha") && text.contains("beta"));
    assert!(
        !text.contains("team-"),
        "export shows a team block:\n{text}"
    );
    assert!(!text.to_ascii_lowercase().contains("password"));
}

#[test]
fn tunnel_sftp_map_refuse_shared_names() {
    // The refusal text of a feature that is off for team servers.
    for feature in ["tunnels", "sftp", "map"] {
        let text = words::team_feature_off(feature);
        assert!(
            text.starts_with("Not available on team servers yet"),
            "{text}"
        );
        assert!(text.contains(feature), "{text}");
        assert_eq!(words::is_clean(&text), Ok(()));
    }
    // A personal name always passes the guard.
    let dir = tempfile::tempdir().unwrap();
    let ctx = bootstrapped(dir.path(), &["web"]);
    let personal = vec!["web".to_string()];
    for feature in ["tunnels", "sftp"] {
        assert_eq!(
            crate::team::view::feature_guard(&ctx.profile, &personal, "web", feature),
            Ok(())
        );
    }
    // Every entry that takes a typed host name calls the guard first.
    assert!(TUNNEL_RS.contains("guard_shared(ctx, &host_name, \"tunnels\")"));
    let guard = SFTP_RS.find("guard_shared(ctx, host, \"sftp\")").unwrap();
    let lookup = SFTP_RS.find("ctx.host_by_name(host)").unwrap();
    assert!(guard < lookup);
}
