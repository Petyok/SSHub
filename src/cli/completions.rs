//! Shell completion generators (bash/zsh/fish).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::app::SortMode;
use crate::secure_fs;

use super::context::CliContext;
use super::filter::apply_filters;
use super::parse::{take_opt, usage};

const CACHE_HEADER: &str = "# sshub-completion-cache v1";

/// Top-level subcommands (static completion tree).
const TOP_LEVEL: &[&str] = &[
    "host",
    "connect",
    "exec",
    "list",
    "groups",
    "group",
    "identity",
    "tunnel",
    "sftp",
    "audit",
    "map",
    "tags",
    "sync",
    "sync-join",
    "sync-now",
    "sync-status",
    "sync-review",
    "sync-revoke",
    "sync-role",
    "sync-approve",
    "sync-factor",
    "sync-factor-register",
    "sync-recovery",
    "sync-mode",
    "sync-exemption",
    "sync-export",
    "sync-migrate",
    "sync-import-kit",
    "sync-phone-enroll",
    "sync-notice",
    "sync-phone-chain",
    "sync-phone-ops",
    "sync-share-request",
    "sync-cert-request",
    "sync-serve",
    "sync-enroll",
    "import",
    "export",
    "completions",
    "theme",
    "team",
    "db",
];

const HOST_SUB: &[&str] = &[
    "list",
    "show",
    "connect",
    "resolve",
    "search",
    "add",
    "edit",
    "rename",
    "delete",
    "duplicate",
    "transfer",
];

const GROUP_SUB: &[&str] = &["list", "show", "add", "edit", "delete", "transfer"];

const IDENTITY_SUB: &[&str] = &[
    "list",
    "show",
    "add",
    "edit",
    "delete",
    "transfer",
    "agent-remove",
];

const TUNNEL_SUB: &[&str] = &[
    "list", "show", "create", "delete", "start", "stop", "transfer",
];

const SFTP_SUB: &[&str] = &["ls", "get", "put", "rm", "mkdir", "rename", "chmod"];

const AUDIT_SUB: &[&str] = &["list", "stats"];

const DB_SUB: &[&str] = &["purge"];

const COMPLETIONS_SUB: &[&str] = &["bash", "zsh", "fish"];

const THEME_SUB: &[&str] = &["check", "list", "show"];

pub fn run(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let mut rest = args.to_vec();
    let shell = match rest.first() {
        Some(s) => s.to_string(),
        None => usage("completions requires a shell (bash|zsh|fish)"),
    };

    if !matches!(shell.as_str(), "bash" | "zsh" | "fish") {
        eprintln!("sshub: unknown completions shell '{shell}'");
        eprintln!("       try: sshub completions bash|zsh|fish");
        return Ok(2);
    }
    rest.remove(0);

    let cache_path = take_opt(&mut rest, "--cache");
    let host_names = load_host_names(ctx, cache_path.as_deref())?;

    if let Some(path) = cache_path {
        write_cache(&path, &host_names)?;
    }

    let script = match shell.as_str() {
        "bash" => render_bash(&host_names),
        "zsh" => render_zsh(&host_names),
        "fish" => render_fish(&host_names),
        _ => unreachable!(),
    };
    print!("{script}");
    Ok(0)
}

fn load_host_names(ctx: &CliContext, cache_path: Option<&str>) -> Result<Vec<String>> {
    if let Some(path) = cache_path {
        if Path::new(path).exists() {
            if let Ok(names) = read_cache(path) {
                return Ok(names);
            }
        }
    }
    host_names(ctx)
}

/// Host names in `sshub host list` order, read from the already open
/// context. Running `host list` as a child process instead would bootstrap a
/// second sshub while the shell that sources this script waits on it.
fn host_names(ctx: &CliContext) -> Result<Vec<String>> {
    let indices = apply_filters(&ctx.hosts, &ctx.store, &[], None, SortMode::Label)?;
    Ok(indices
        .into_iter()
        .map(|i| ctx.hosts[i].name().to_string())
        .collect())
}

fn write_cache(path: &str, names: &[String]) -> Result<()> {
    let p = PathBuf::from(path);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create cache directory {}", parent.display()))?;
            secure_fs::restrict_dir(parent);
        }
    }
    let mut body = String::from(CACHE_HEADER);
    body.push('\n');
    for n in names {
        body.push_str(n);
        body.push('\n');
    }
    fs::write(&p, &body).with_context(|| format!("write completion cache {}", p.display()))?;
    secure_fs::restrict_file(&p);
    Ok(())
}

fn read_cache(path: &str) -> Result<Vec<String>> {
    let content = fs::read_to_string(path).with_context(|| format!("read cache {path}"))?;
    Ok(content
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(str::to_string)
        .collect())
}

fn words_csv(items: &[&str]) -> String {
    items.join(" ")
}

/// Escape a host name for a bash double-quoted context (`local hosts="..."`),
/// neutralizing string-breakout and command substitution. Host names are not
/// restricted to a safe charset, and the generated script is sourced, so an
/// unescaped name like `$(...)` would execute at completion-load time.
fn bash_dq(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '"' | '`' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// POSIX single-quote a token for a zsh array literal (`hosts=(...)`).
fn sq(name: &str) -> String {
    format!("'{}'", name.replace('\'', "'\\''"))
}

/// Single-quote a token for fish (`-a '...'`); inside '...' fish only treats
/// `\'` and `\\` as escapes.
fn fish_sq(name: &str) -> String {
    format!("'{}'", name.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn bash_host_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| bash_dq(n))
        .collect::<Vec<_>>()
        .join(" ")
}

fn zsh_host_list(names: &[String]) -> String {
    names.iter().map(|n| sq(n)).collect::<Vec<_>>().join(" ")
}

pub(crate) fn render_bash(host_names: &[String]) -> String {
    format!(
        r#"# sshub bash completion
_sshub_completions() {{
    local cur prev
    cur="${{COMP_WORDS[COMP_CWORD]}}"
    prev="${{COMP_WORDS[COMP_CWORD-1]}}"

    local top="{top}"
    local host_sub="{host_sub}"
    local group_sub="{group_sub}"
    local identity_sub="{identity_sub}"
    local tunnel_sub="{tunnel_sub}"
    local sftp_sub="{sftp_sub}"
    local audit_sub="{audit_sub}"
    local db_sub="{db_sub}"
    local completions_sub="{completions_sub}"
    local theme_sub="{theme_sub}"
    local team_sub="{team_sub}"
    local hosts="{hosts}"

    if (( COMP_CWORD == 1 )); then
        COMPREPLY=( $(compgen -W "$top" -- "$cur") )
        return
    fi

    case "${{COMP_WORDS[1]}}" in
        host)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$host_sub" -- "$cur") )
            elif (( COMP_CWORD >= 3 )) && [[ "${{COMP_WORDS[2]}}" == @(connect|show|resolve|delete|duplicate) ]]; then
                COMPREPLY=( $(compgen -W "$hosts" -- "$cur") )
            fi
            ;;
        connect|exec)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$hosts" -- "$cur") )
            fi
            ;;
        list)
            COMPREPLY=( $(compgen -W "--tag --group --sort --format plain json" -- "$cur") )
            ;;
        groups|group)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$group_sub" -- "$cur") )
            fi
            ;;
        identity)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$identity_sub" -- "$cur") )
            fi
            ;;
        tunnel)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$tunnel_sub" -- "$cur") )
            fi
            ;;
        sftp)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$sftp_sub" -- "$cur") )
            elif (( COMP_CWORD == 3 )); then
                COMPREPLY=( $(compgen -W "$hosts" -- "$cur") )
            fi
            ;;
        audit)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$audit_sub" -- "$cur") )
            fi
            ;;
        db)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$db_sub" -- "$cur") )
            fi
            ;;
        completions)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$completions_sub" -- "$cur") )
            fi
            ;;
        theme)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$theme_sub" -- "$cur") )
            fi
            ;;
        team)
            if (( COMP_CWORD == 2 )); then
                COMPREPLY=( $(compgen -W "$team_sub" -- "$cur") )
            else
                COMPREPLY=( $(compgen -W "--team --json" -- "$cur") )
            fi
            ;;
        sync-now)
            COMPREPLY=( $(compgen -W "--team --format plain json" -- "$cur") )
            ;;
        tags|sync|import|export|sync-now|sync-status|sync-review|sync-revoke|sync-role|sync-approve|sync-factor|sync-factor-register|sync-recovery|sync-mode|sync-exemption|sync-export|sync-migrate|sync-import-kit|sync-phone-enroll|sync-notice|sync-phone-chain|sync-phone-ops|sync-share-request|sync-cert-request)
            COMPREPLY=( $(compgen -W "--format plain json --stdout -o --cache" -- "$cur") )
            ;;
    esac
}}
complete -F _sshub_completions sshub
"#,
        top = words_csv(TOP_LEVEL),
        host_sub = words_csv(HOST_SUB),
        group_sub = words_csv(GROUP_SUB),
        identity_sub = words_csv(IDENTITY_SUB),
        tunnel_sub = words_csv(TUNNEL_SUB),
        sftp_sub = words_csv(SFTP_SUB),
        audit_sub = words_csv(AUDIT_SUB),
        db_sub = words_csv(DB_SUB),
        completions_sub = words_csv(COMPLETIONS_SUB),
        theme_sub = words_csv(THEME_SUB),
        team_sub = words_csv(super::team_cmd::VERBS),
        hosts = bash_host_list(host_names),
    )
}

pub(crate) fn render_zsh(host_names: &[String]) -> String {
    format!(
        r#"#compdef sshub
# sshub zsh completion

local -a top_cmds host_cmds group_cmds identity_cmds tunnel_cmds sftp_cmds audit_cmds db_cmds completion_cmds theme_cmds team_cmds hosts

top_cmds=({top})
host_cmds=({host_sub})
group_cmds=({group_sub})
identity_cmds=({identity_sub})
tunnel_cmds=({tunnel_sub})
sftp_cmds=({sftp_sub})
audit_cmds=({audit_sub})
db_cmds=({db_sub})
completion_cmds=({completions_sub})
theme_cmds=({theme_sub})
team_cmds=({team_sub})
hosts=({hosts})

_sshub() {{
    local curcontext="$curcontext" state line
    typeset -A opt_args

    _arguments -C \
        '1:command:->cmd' \
        '*::arg:->args'

    case $state in
        cmd)
            _describe 'command' top_cmds
            ;;
        args)
            case $words[2] in
                host)
                    if (( CURRENT == 3 )); then
                        _describe 'subcommand' host_cmds
                    elif (( CURRENT >= 4 )) && [[ $words[3] == (connect|show|resolve|delete|duplicate) ]]; then
                        _describe 'host' hosts
                    fi
                    ;;
                connect|exec)
                    (( CURRENT == 3 )) && _describe 'host' hosts
                    ;;
                groups|group)
                    (( CURRENT == 3 )) && _describe 'subcommand' group_cmds
                    ;;
                identity)
                    (( CURRENT == 3 )) && _describe 'subcommand' identity_cmds
                    ;;
                tunnel)
                    (( CURRENT == 3 )) && _describe 'subcommand' tunnel_cmds
                    ;;
                sftp)
                    if (( CURRENT == 3 )); then
                        _describe 'subcommand' sftp_cmds
                    elif (( CURRENT == 4 )); then
                        _describe 'host' hosts
                    fi
                    ;;
                audit)
                    (( CURRENT == 3 )) && _describe 'subcommand' audit_cmds
                    ;;
                db)
                    (( CURRENT == 3 )) && _describe 'subcommand' db_cmds
                    ;;
                completions)
                    (( CURRENT == 3 )) && _describe 'shell' completion_cmds
                    ;;
                theme)
                    (( CURRENT == 3 )) && _describe 'subcommand' theme_cmds
                    ;;
                team)
                    if (( CURRENT == 3 )); then
                        _describe 'subcommand' team_cmds
                    else
                        compadd -- --team --json
                    fi
                    ;;
                sync-now)
                    compadd -- --team --format
                    ;;
            esac
            ;;
    esac
}}

# Works both ways: as an fpath autoload file (zsh calls the function directly)
# and when sourced from .zshrc (register it with compdef).
if [ "$funcstack[1]" = "_sshub" ]; then
    _sshub "$@"
else
    compdef _sshub sshub
fi
"#,
        top = TOP_LEVEL.join(" "),
        host_sub = HOST_SUB.join(" "),
        group_sub = GROUP_SUB.join(" "),
        identity_sub = IDENTITY_SUB.join(" "),
        tunnel_sub = TUNNEL_SUB.join(" "),
        sftp_sub = SFTP_SUB.join(" "),
        audit_sub = AUDIT_SUB.join(" "),
        db_sub = DB_SUB.join(" "),
        completions_sub = COMPLETIONS_SUB.join(" "),
        theme_sub = THEME_SUB.join(" "),
        team_sub = super::team_cmd::VERBS.join(" "),
        hosts = zsh_host_list(host_names),
    )
}

pub(crate) fn render_fish(host_names: &[String]) -> String {
    let mut out = String::from("# sshub fish completion\n\n");
    out.push_str("complete -c sshub -f\n\n");

    for cmd in TOP_LEVEL {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_use_subcommand' -a '{cmd}'\n"
        ));
    }

    for sub in HOST_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from host connect' -a '{sub}'\n"
        ));
    }
    for sub in GROUP_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from groups group' -a '{sub}'\n"
        ));
    }
    for sub in IDENTITY_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from identity' -a '{sub}'\n"
        ));
    }
    for sub in TUNNEL_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from tunnel' -a '{sub}'\n"
        ));
    }
    for sub in SFTP_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from sftp' -a '{sub}'\n"
        ));
    }
    for sub in AUDIT_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from audit' -a '{sub}'\n"
        ));
    }
    for sub in DB_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from db' -a '{sub}'\n"
        ));
    }
    for sub in COMPLETIONS_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from completions' -a '{sub}'\n"
        ));
    }
    for sub in THEME_SUB {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from theme' -a '{sub}'\n"
        ));
    }

    for sub in super::team_cmd::VERBS {
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from team; and not __fish_seen_subcommand_from {verbs}' -a '{sub}'\n",
            verbs = super::team_cmd::VERBS.join(" ")
        ));
    }
    out.push_str(
        "complete -c sshub -n '__fish_seen_subcommand_from team' -l team -r -d 'team id or name'\n",
    );
    out.push_str("complete -c sshub -n '__fish_seen_subcommand_from team' -l json -d 'machine readable output'\n");
    out.push_str("complete -c sshub -n '__fish_seen_subcommand_from sync-now' -l team -r -d 'team id or name'\n");

    for name in host_names {
        let q = fish_sq(name);
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from host connect; and __fish_seen_subcommand_from connect show resolve delete duplicate' -a {q}\n"
        ));
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from exec' -a {q}\n"
        ));
        out.push_str(&format!(
            "complete -c sshub -n '__fish_seen_subcommand_from sftp; and not __fish_seen_subcommand_from ls get put rm mkdir rename chmod' -a {q}\n"
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.cache");
        let names = vec!["web".into(), "db".into()];
        write_cache(path.to_str().unwrap(), &names).unwrap();
        let read = read_cache(path.to_str().unwrap()).unwrap();
        assert_eq!(read, names);
    }

    /// The names come from the profile's store, in `host list` order (label
    /// sort), not from a child `sshub host list` process.
    #[test]
    fn host_names_come_from_the_store_in_host_list_order() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::cli::context::tests::bootstrapped(dir.path(), &["zeta", "alpha"]);
        let names = load_host_names(&ctx, None).unwrap();
        assert_eq!(names, ["alpha", "zeta"]);
        assert!(render_zsh(&names).contains("'alpha' 'zeta'"));
    }

    #[test]
    fn bash_script_contains_top_level() {
        let script = render_bash(&["prod".into()]);
        assert!(script.contains("host"));
        assert!(script.contains("group"));
        assert!(script.contains("prod"));
    }

    /// One assertion per shell: a new top-level command is useless if the
    /// generated completions do not offer its subcommands.
    #[test]
    fn every_shell_completes_the_theme_subcommands() {
        let bash = render_bash(&[]);
        assert!(
            bash.contains("local theme_sub=\"check list show\""),
            "bash: {bash}"
        );
        let zsh = render_zsh(&[]);
        assert!(zsh.contains("theme_cmds=(check list show)"), "zsh: {zsh}");
        let fish = render_fish(&[]);
        assert!(
            fish.contains("complete -c sshub -n '__fish_seen_subcommand_from theme' -a 'check'"),
            "fish: {fish}"
        );
        for script in [&bash, &zsh, &fish] {
            assert!(script.contains("theme"), "top level must list theme");
        }
    }

    /// Regression: the profile `transfer` subcommands of host, group, identity
    /// and tunnel were missing from these hand-kept lists, so no shell offered
    /// them.
    #[test]
    fn every_shell_completes_the_transfer_subcommands() {
        let bash = render_bash(&[]);
        let zsh = render_zsh(&[]);
        let fish = render_fish(&[]);
        for (bash_var, zsh_var, fish_cond) in [
            ("host_sub", "host_cmds", "host connect"),
            ("group_sub", "group_cmds", "groups group"),
            ("identity_sub", "identity_cmds", "identity"),
            ("tunnel_sub", "tunnel_cmds", "tunnel"),
        ] {
            let line = bash
                .lines()
                .find(|l| l.contains(&format!("local {bash_var}=")))
                .unwrap();
            assert!(line.contains("transfer"), "bash: {line}");
            let line = zsh
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{zsh_var}=(")))
                .unwrap();
            assert!(line.contains("transfer"), "zsh: {line}");
            let entry = format!(
                "complete -c sshub -n '__fish_seen_subcommand_from {fish_cond}' -a 'transfer'"
            );
            assert!(fish.contains(&entry), "fish lacks: {entry}");
        }
    }

    #[test]
    fn host_names_are_shell_escaped() {
        let names = vec!["x$(id)".to_string(), "q'z".to_string()];
        let bash = render_bash(&names);
        assert!(
            bash.contains("x\\$(id)"),
            "bash must escape $ in host names: {bash}"
        );
        let zsh = render_zsh(&names);
        assert!(
            zsh.contains("'q'\\''z'"),
            "zsh must single-quote-escape host names: {zsh}"
        );
        let fish = render_fish(&names);
        assert!(
            fish.contains("'q\\'z'"),
            "fish must escape quotes in host names: {fish}"
        );
    }
}
