//! `sshub exec <host> -- <command>`: run one command on a saved host.
//!
//! `sshub connect` hands the terminal to ssh for a human; this is the scripted
//! counterpart. stdio passes through, the remote exit code becomes ours, and
//! nothing here ever prompts. Session logging is deliberately skipped — the
//! `script(1)` wrapper `connect` uses fights output redirection, which is the
//! whole point of exec.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::app::{
    prepare_cli_connect_argv, resolve_pending_secret, resolved_session_argv, session_argv_for_entry,
};
use crate::cli::context::{qualified_name, CliContext, HostTarget};
use crate::cli::host::unresolved_text;
use crate::cli::parse::{self, OutputFormat};
use crate::session::askpass::AskpassSecret;
use crate::session_transport::SessionTransport;
use crate::team::connect::{self, Decision};
use crate::team::view::SharedHost;
use crate::team::words;

/// What `timeout(1)` exits with when it kills the child; mirrored so a script
/// can treat `sshub exec --timeout` the same way it treats `timeout`.
const EXIT_TIMEOUT: i32 = 124;

/// How often the timeout path checks on the child. std has no timed wait, and
/// 50ms is noise next to the round-trip of any real remote command.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Serialize)]
struct ExecRecord<'a> {
    host: &'a str,
    command: &'a str,
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration_ms: u128,
}

pub fn run(ctx: &mut CliContext, args: &[String]) -> Result<i32> {
    let (mut head, after_dashes) = split_at_dashes(args);

    let verbose = parse::take_flag(&mut head, "--verbose") || parse::take_flag(&mut head, "-v");
    let tty = parse::take_flag(&mut head, "--tty");
    let fmt = parse::parse_format(&head).map_err(anyhow::Error::msg)?;
    parse::take_opt(&mut head, "--format");
    // `take_opt` cannot tell "flag absent" from "flag without a value", and for
    // the flag that is the whole safety net of a scripted run, silently having
    // no timeout is the wrong way to fail.
    let timeout = match head.iter().position(|a| a == "--timeout") {
        Some(_) => {
            let raw = parse::take_opt(&mut head, "--timeout")
                .unwrap_or_else(|| parse::usage("--timeout requires a value in whole seconds"));
            let secs: u64 = raw
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --timeout '{raw}' (whole seconds)"))?;
            if secs == 0 {
                parse::usage("--timeout must be at least 1 second");
            }
            Some(Duration::from_secs(secs))
        }
        None => None,
    };

    let pos = parse::positional(&head);
    let Some(name) = pos.first().map(|s| s.to_string()) else {
        parse::usage("exec requires a host: sshub exec <host> -- <command>");
    };
    let command = match after_dashes {
        Some(cmd) => cmd,
        None => {
            // Every flag exec knows has been taken out of `head` by now, and
            // `positional` drops what is left over, so an unknown exec flag or a
            // flag meant for the remote command would vanish without a word.
            if let Some(flag) = head.iter().find(|a| a.starts_with('-')) {
                parse::usage(&format!(
                    "'{flag}' is not an exec flag; put the remote command after `--`: \
                     sshub exec {name} -- <command>"
                ));
            }
            pos[1..].join(" ")
        }
    };
    if command.trim().is_empty() {
        parse::usage("exec requires a command: sshub exec <host> -- <command>");
    }

    let target = ctx.resolve_host(&name, false);
    if let Some(text) = unresolved_text("exec", &target, &name) {
        eprintln!("{text}");
        return Ok(1);
    }
    let (argv, extra_env, askpass_guard, host_name, username) = match target {
        HostTarget::Shared(h) => {
            // No secret store, no askpass, no personal row: only `team::connect`.
            if let Err(text) = exec_gate(&name, &h) {
                eprintln!("{text}");
                return Ok(1);
            }
            let argv = exec_argv(
                connect::argv(&h),
                h.fields.remote_command.as_deref(),
                &command,
                tty,
                true,
            );
            (
                argv,
                Vec::new(),
                None::<AskpassSecret>,
                qualified_name(&h),
                h.fields.username.clone(),
            )
        }
        other => {
            let entry = match other {
                HostTarget::Personal(entry) => entry.clone(),
                _ => ctx.host_by_name(&name)?.clone(),
            };
            let resolved = match entry.managed() {
                Some(m) => Some(ctx.store.resolve_connection(m)?),
                None => None,
            };
            let effective_transport = resolved
                .as_ref()
                .map(|r| r.transport)
                .unwrap_or_else(|| entry.session_transport());
            // mosh has no one-shot command mode: `mosh host -- cmd` opens an interactive
            // session anyway, which for a script means a hang, not an error.
            if matches!(effective_transport, SessionTransport::Mosh) {
                anyhow::bail!(
                    "host '{name}' uses the mosh transport, which cannot run a one-shot command — \
                     use `sshub connect {name}`, or switch the host to the ssh transport"
                );
            }

            let host_name = entry.name().to_string();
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
            // The jump hosts' own stored passwords: a hop that asks is answered with
            // its own, never with the destination's.
            let hops = crate::app::hop_secrets(
                &ctx.store,
                &ctx.hosts,
                ctx.password_store(),
                resolved.as_ref().and_then(|r| r.proxy_jump.as_deref()),
            );
            let base_argv = match (entry.managed(), resolved.as_ref()) {
                (Some(m), Some(r)) => resolved_session_argv(m, r),
                _ => session_argv_for_entry(&entry),
            };
            let argv = exec_argv(
                prepare_cli_connect_argv(base_argv, pending_secret.is_some(), verbose),
                entry.ssh_host().remote_command.as_deref(),
                &command,
                tty,
                // BatchMode also switches off the askpass helper, so it can only go in
                // when there is no staged secret to hand over. Without a secret exec
                // must never sit on a prompt: ssh reads those from /dev/tty, so
                // redirecting stdin does not save a script from hanging forever.
                pending_secret.is_none() && hops.is_empty(),
            );

            let mut askpass_guard = None;
            let mut extra_env: Vec<(String, String)> = Vec::new();
            if pending_secret.is_some() || !hops.is_empty() {
                if let Ok(exe) = crate::session::askpass::helper_exe() {
                    if let Ok(guard) = AskpassSecret::staged(pending_secret.as_ref(), &hops) {
                        extra_env = guard.env(&exe);
                        askpass_guard = Some(guard);
                    }
                }
            }
            // Legacy ssh_config hosts have no managed record, so fall back to the
            // resolved SshHost rather than logging username=None.
            let ssh = entry.ssh_host();
            let username = entry
                .managed()
                .and_then(|m| {
                    m.username
                        .clone()
                        .or_else(|| m.identity.as_ref().and_then(|i| i.username.clone()))
                })
                .or(ssh.user);
            (argv, extra_env, askpass_guard, host_name, username)
        }
    };

    let json = matches!(fmt, OutputFormat::Json);
    let program = argv.first().context("empty exec argv")?;
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..]);
    // stdin is inherited in both modes so `echo … | sshub exec db -- 'psql -f -'`
    // works; only the output side is buffered, and only for JSON.
    cmd.stdin(Stdio::inherit());
    cmd.stdout(if json {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    cmd.stderr(if json {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    for (k, v) in &extra_env {
        cmd.env(k, v);
    }
    if timeout.is_some() {
        spawn_group(&mut cmd);
    }

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => {
            // The command itself is never logged: it can carry a password in an
            // argument, and the audit log is not the place to keep one.
            let _ = ctx.store.log_auth_event(
                &host_name,
                username.as_deref(),
                "exec",
                "launched",
                "cli exec",
                None,
            );
            child
        }
        Err(e) => {
            let msg = format!("spawn failed: {e:#}");
            let _ = ctx.store.log_auth_event(
                &host_name,
                username.as_deref(),
                "exec",
                "fail",
                &msg,
                None,
            );
            eprintln!("sshub: {msg}");
            // A JSON caller gets a record even here: an empty stdout is not
            // something a parser on the other end can act on.
            if matches!(fmt, OutputFormat::Json) {
                let record = ExecRecord {
                    host: &host_name,
                    command: &command,
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("sshub: {msg}\n"),
                    duration_ms: started.elapsed().as_millis(),
                };
                println!("{}", serde_json::to_string_pretty(&record)?);
            }
            return Ok(1);
        }
    };

    // Drain the pipes on their own threads: a command that outfills the pipe
    // buffer would otherwise block forever while we poll for the timeout.
    let readers = json.then(|| (drain(child.stdout.take()), drain(child.stderr.take())));
    let (status, timed_out) = wait_or_kill(&mut child, timeout)?;
    let (stdout, stderr) = match readers {
        Some((out, err)) => (
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default(),
        ),
        None => (String::new(), String::new()),
    };

    let exit_code = if timed_out {
        // The local ssh is what gets killed. A remote command started without a
        // PTY can outlive the connection, so promising more than this would be
        // a lie.
        eprintln!("sshub: exec timed out after {}s, killed ssh", {
            timeout.map(|t| t.as_secs()).unwrap_or(0)
        });
        EXIT_TIMEOUT
    } else {
        status.code().unwrap_or(1)
    };

    if json {
        let record = ExecRecord {
            host: &host_name,
            command: &command,
            exit_code,
            stdout,
            stderr,
            duration_ms: started.elapsed().as_millis(),
        };
        println!("{}", serde_json::to_string_pretty(&record)?);
    }

    drop(askpass_guard);
    Ok(exit_code)
}

/// A shared host runs a command only by its qualified name and only when
/// `team::connect` would send without asking: exec never prompts.
pub(crate) fn exec_gate(typed: &str, h: &SharedHost) -> Result<(), String> {
    let q = qualified_name(h);
    if !typed.contains('/') {
        let tail = format!("Use {q}.");
        return Err(words::cant(
            &format!("run on {typed}"),
            "team servers are addressed as <space>/<name>",
            &[tail.as_str()],
        ));
    }
    let action = format!("run on {q}");
    let open = format!("Open it once in a terminal with sshub connect {q}.");
    if h.fields.transport.as_deref() == Some("mosh") {
        return Err(words::cant(
            &action,
            "it uses the mosh transport, which cannot run a one-shot command",
            &[open.as_str()],
        ));
    }
    match connect::decide(h) {
        Decision::Send => Ok(()),
        Decision::PromptFirstUse(_) => Err(words::cant(
            &action,
            "it has no saved fingerprint yet",
            &[open.as_str()],
        )),
        Decision::PromptBinding(_) => Err(words::cant(
            &action,
            "the team changed where it points and needs your confirmation",
            &[open.as_str()],
        )),
    }
}

/// Split argv at the first `--`: everything before it is ours, everything after
/// is the remote command, joined with spaces exactly the way ssh joins its own
/// trailing arguments. `None` when there is no `--` at all.
pub(crate) fn split_at_dashes(args: &[String]) -> (Vec<String>, Option<String>) {
    match args.iter().position(|a| a == "--") {
        Some(i) => (args[..i].to_vec(), Some(args[i + 1..].join(" "))),
        None => (args.to_vec(), None),
    }
}

/// The part of `rest` that may carry sshub's own `--help` / `-h`. Anything after
/// `--` belongs to the remote command: `sshub exec web -- ls -h` lists a remote
/// directory, it does not print our help.
pub(crate) fn help_scan(rest: &[String]) -> &[String] {
    match rest.iter().position(|a| a == "--") {
        Some(i) => &rest[..i],
        None => rest,
    }
}

/// Turn a connect argv into an exec argv: no PTY unless asked for, no prompts,
/// no inherited remote command, and the ad-hoc command appended after the
/// target.
///
/// A stored per-host remote command reaches ssh two different ways, and the
/// command typed on the exec line has to beat both:
///
/// - launcher-managed hosts carry it as a trailing `-- <cmd>` in the argv
///   (see `build_ssh_argv`), which is truncated off here;
/// - `ssh_config` hosts connect by alias, so the argv has nothing to strip and
///   ssh reads `RemoteCommand` from the config itself — where it does not merely
///   lose, it makes ssh refuse the run outright with "Cannot execute
///   command-line and remote command" (exit 255). `RemoteCommand=none` is what
///   clears it.
pub(crate) fn exec_argv(
    mut argv: Vec<String>,
    stored_remote_command: Option<&str>,
    command: &str,
    tty: bool,
    batch: bool,
) -> Vec<String> {
    if let Some(stored) = stored_remote_command.filter(|s| !s.is_empty()) {
        let n = argv.len();
        if n >= 2 && argv[n - 1] == stored && argv[n - 2] == "--" {
            argv.truncate(n - 2);
        }
    }
    // `-T` keeps this batch-friendly; `-tt` forces a PTY for the commands that
    // insist on one (sudo without NOPASSWD, top).
    argv.insert(1, if tty { "-tt" } else { "-T" }.to_string());
    argv.splice(1..1, ["-o".to_string(), "RemoteCommand=none".to_string()]);
    if batch {
        argv.splice(1..1, ["-o".to_string(), "BatchMode=yes".to_string()]);
    }
    argv.push("--".into());
    argv.push(command.to_string());
    argv
}

/// Read a child pipe to the end on its own thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut pipe) = pipe {
            // Lossy on purpose: a remote command may emit anything, and exec
            // still has to report its exit code.
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            buf = String::from_utf8_lossy(&bytes).into_owned();
        }
        buf
    })
}

/// Wait for `child`, killing it once `timeout` has passed. The bool is true when
/// it was killed rather than having exited on its own.
///
/// Killing takes the whole process group, not just ssh: with `ProxyJump` ssh
/// spawns an `ssh -W` helper that inherits our pipes, and killing only the
/// parent leaves that helper holding them open — the drain threads below then
/// never see EOF and `--timeout` never returns. See `spawn_group` for why the
/// group only exists when a timeout was asked for.
fn wait_or_kill(child: &mut Child, timeout: Option<Duration>) -> Result<(ExitStatus, bool)> {
    let Some(limit) = timeout else {
        return Ok((child.wait().context("wait exec child")?, false));
    };
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().context("poll exec child")? {
            return Ok((status, false));
        }
        if Instant::now() >= deadline {
            kill_group(child);
            return Ok((child.wait().context("reap timed-out exec child")?, true));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Put the child in its own process group so the timeout can kill everything it
/// spawned. Only done when a timeout was given: a process group of its own also
/// takes the child out of the terminal's foreground group, so `Ctrl-C` would
/// stop reaching ssh — an acceptable trade for a run that already declared a
/// deadline, but not for one that did not.
#[cfg(unix)]
pub(crate) fn spawn_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
pub(crate) fn spawn_group(_cmd: &mut Command) {}

#[cfg(unix)]
pub(crate) fn kill_group(child: &Child) {
    // SIGKILL the group; the child is its own group leader (`process_group(0)`),
    // so its pid is the group id. Falls back to the single child if the group
    // call fails, which is all a non-group spawn could have killed anyway.
    let pid = child.id() as i32;
    if unsafe { libc::killpg(pid, libc::SIGKILL) } != 0 {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_group(child: &mut Child) {
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn exec_argv_appends_the_command_after_the_target() {
        let argv = exec_argv(
            s(&["ssh", "-p", "2222", "root@10.0.0.1"]),
            None,
            "uptime",
            false,
            false,
        );
        assert_eq!(
            argv,
            s(&[
                "ssh",
                "-o",
                "RemoteCommand=none",
                "-T",
                "-p",
                "2222",
                "root@10.0.0.1",
                "--",
                "uptime"
            ])
        );
    }

    #[test]
    fn exec_argv_tty_flag_forces_a_pty() {
        let argv = exec_argv(s(&["ssh", "web"]), None, "sudo reboot", true, false);
        assert!(argv.contains(&"-tt".to_string()) && !argv.contains(&"-T".to_string()));
        assert_eq!(&argv[argv.len() - 3..], s(&["web", "--", "sudo reboot"]));
    }

    /// Without a stored secret nothing can answer a prompt, and ssh reads its
    /// prompts from `/dev/tty` — a script with redirected stdin still hangs.
    #[test]
    fn exec_argv_without_a_staged_secret_runs_in_batch_mode() {
        let batch = exec_argv(s(&["ssh", "web"]), None, "uptime", false, true);
        assert!(batch.windows(2).any(|w| w == s(&["-o", "BatchMode=yes"])));

        // With a secret staged, BatchMode would switch the askpass helper off.
        let staged = exec_argv(s(&["ssh", "web"]), None, "uptime", false, false);
        assert!(!staged.iter().any(|a| a == "BatchMode=yes"));
    }

    #[test]
    fn exec_argv_ad_hoc_command_replaces_a_stored_remote_command() {
        // Built by the real thing rather than hand-written, so a change to how
        // `build_ssh_argv` emits the stored command fails this test instead of
        // silently making the truncation below a no-op.
        let mut host = crate::ssh::SshHost::new("web");
        host.hostname = Some("10.0.0.7".into());
        host.remote_command = Some("tmux attach".into());
        let stored = crate::ssh::build_ssh_argv(&host);
        assert_eq!(&stored[stored.len() - 2..], s(&["--", "tmux attach"]));

        let argv = exec_argv(stored, Some("tmux attach"), "uptime", false, false);
        assert_eq!(&argv[argv.len() - 3..], s(&["10.0.0.7", "--", "uptime"]));
        assert_eq!(argv.iter().filter(|a| *a == "--").count(), 1);
        assert!(!argv.iter().any(|a| a == "tmux attach"));
    }

    #[test]
    fn exec_argv_keeps_a_trailing_word_that_only_looks_like_a_stored_command() {
        // No `--` before it, so it is the target, not a stored remote command.
        let argv = exec_argv(s(&["ssh", "web"]), Some("web"), "uptime", false, false);
        assert_eq!(&argv[argv.len() - 3..], s(&["web", "--", "uptime"]));
    }

    #[test]
    fn split_at_dashes_takes_everything_after_the_separator_as_the_command() {
        let (head, cmd) = split_at_dashes(&s(&["web", "--tty", "--", "tail", "-n", "5", "log"]));
        assert_eq!(head, s(&["web", "--tty"]));
        assert_eq!(cmd.as_deref(), Some("tail -n 5 log"));
    }

    /// The docs now promise that quoting sends a shell operator to the far side
    /// (`-- 'ls && uptime'`), so the operator has to survive as one argv word —
    /// unquoted, the local shell splits the line before we are even started.
    #[test]
    fn a_quoted_shell_operator_reaches_ssh_as_one_word() {
        let (head, cmd) = split_at_dashes(&s(&["web", "--", "ls && uptime"]));
        assert_eq!(head, s(&["web"]));
        assert_eq!(cmd.as_deref(), Some("ls && uptime"));

        let argv = exec_argv(s(&["ssh", "web"]), None, "ls && uptime", false, false);
        assert_eq!(
            &argv[argv.len() - 2..],
            &s(&["--", "ls && uptime"])[..],
            "the operator must stay in one word: {argv:?}"
        );
    }

    #[test]
    fn split_at_dashes_without_a_separator_leaves_the_command_to_the_positionals() {
        let (head, cmd) = split_at_dashes(&s(&["web", "uptime"]));
        assert_eq!(head, s(&["web", "uptime"]));
        assert_eq!(cmd, None);
    }

    /// Differential test against OpenSSH: the argv `exec_argv` builds has to be
    /// one real ssh parses as *this* host, with the PTY policy we asked for.
    /// `ssh -G` resolves a command line and exits without connecting, so this
    /// needs neither network nor server. `-F /dev/null` keeps the developer's
    /// own `~/.ssh/config` out of the answer.
    ///
    /// What it does not prove: `-G` never echoes a remote command given on the
    /// command line, so nothing here checks how ssh joins the words after `--`.
    /// That claim is only covered by the unit tests above.
    #[test]
    fn argv_is_understood_by_real_ssh() {
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }

        // `-T` is spelled "no" by OpenSSH < 10 and "false" by newer ones.
        for (tty, want_tty) in [(false, ["no", "false"]), (true, ["force", "force"])] {
            let argv = exec_argv(
                s(&["ssh", "-p", "2222", "deploy@10.0.0.5"]),
                None,
                "tail -n 5 /var/log/app.log",
                tty,
                true,
            );
            let out = Command::new("ssh")
                .args(["-F", "/dev/null", "-G"])
                .args(&argv[1..])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "ssh rejected the argv we build: {argv:?}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );

            let cfg = String::from_utf8_lossy(&out.stdout);
            let field = |key: &str| {
                cfg.lines()
                    .find_map(|l| l.strip_prefix(&format!("{key} ")))
                    .map(str::trim)
            };
            // The target still resolves the way we meant it to: a command
            // appended in the wrong place would land ssh on another host.
            assert_eq!(field("hostname"), Some("10.0.0.5"), "argv {argv:?}");
            assert_eq!(field("user"), Some("deploy"), "argv {argv:?}");
            assert_eq!(field("port"), Some("2222"), "argv {argv:?}");
            let requesttty = field("requesttty").unwrap_or("<missing>");
            assert!(
                want_tty.contains(&requesttty),
                "ssh read {requesttty:?} out of {argv:?}, expected one of {want_tty:?}"
            );
        }
    }

    /// The other half of the OpenSSH oracle, and the one `-F /dev/null` above
    /// cannot see: a host whose `~/.ssh/config` sets `RemoteCommand` makes ssh
    /// refuse a command line outright — "Cannot execute command-line and remote
    /// command", exit 255 — rather than letting the ad-hoc command win. Asked of
    /// the real ssh, with a real config, because that refusal is ssh's rule and
    /// no test we write ourselves would know it.
    #[test]
    fn a_config_remote_command_does_not_defeat_the_ad_hoc_command() {
        use std::io::Write;
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        let mut f = std::fs::File::create(&cfg).unwrap();
        writeln!(
            f,
            "Host rc-host\n    HostName 10.0.0.8\n    RemoteCommand tmux attach"
        )
        .unwrap();
        drop(f);

        // Alias-form argv, the shape `ssh_argv_for_entry` builds for an
        // ssh_config-sourced host: nothing to truncate, the stored command
        // lives in the config file.
        let argv = exec_argv(s(&["ssh", "rc-host"]), None, "uptime", false, true);
        let out = Command::new("ssh")
            .arg("-F")
            .arg(&cfg)
            .arg("-G")
            .args(&argv[1..])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ssh refused the argv we build for a host with a config RemoteCommand: {argv:?}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // And the same argv without our `RemoteCommand=none` is what ssh
        // refuses — so the option above is load-bearing, not decoration. This
        // is the failure the feature would ship with if it were dropped.
        let stripped: Vec<String> = argv[1..]
            .iter()
            .enumerate()
            .filter(|(i, a)| {
                a.as_str() != "RemoteCommand=none"
                    && argv[1..].get(i + 1).map(String::as_str) != Some("RemoteCommand=none")
            })
            .map(|(_, a)| a.clone())
            .collect();
        let refused = Command::new("ssh")
            .arg("-F")
            .arg(&cfg)
            .arg("-G")
            .args(&stripped)
            .output()
            .unwrap();
        assert!(
            !refused.status.success(),
            "expected ssh to refuse {stripped:?} against a config RemoteCommand"
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("remote command"),
            "unexpected refusal: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }

    #[test]
    fn help_scan_ignores_flags_meant_for_the_remote_command() {
        assert!(help_scan(&s(&["web", "--", "ls", "-h"]))
            .iter()
            .all(|a| a != "-h"));
        assert!(help_scan(&s(&["web", "--help"]))
            .iter()
            .any(|a| a == "--help"));
    }
}
