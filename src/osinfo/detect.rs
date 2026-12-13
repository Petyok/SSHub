//! Background OS-detection worker.
//!
//! Mirrors [`crate::ping`]'s worker shape: a single thread blocking on an mpsc
//! `Receiver<OsDetectCmd>`, self-terminating when the command `Sender` drops.
//! For each command it shells a short, non-interactive `ssh` probe that prints
//! `/etc/os-release` (falling back to `uname -s`), feeds the output through
//! [`crate::osinfo::parse_os`], and emits [`OsDetectEvent::Detected`] when a
//! canonical id is recognised, [`OsDetectEvent::Unrecognised`] for output it
//! cannot map, and [`OsDetectEvent::Failed`] when the probe did not run. A
//! failure leaves the host's `os_icon` empty and the probe is retried on the
//! next connect; unrecognised output is not asked again.

use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::osinfo::parse_os;
use crate::session::askpass::AskpassSecret;
use crate::session::hop_auth::HopSecret;
use crate::session::PendingSecret;

/// Request to probe one host for its operating system.
pub struct OsDetectCmd {
    /// Managed host id the result is written back to.
    pub host_id: i64,
    /// Base ssh argv (from `ssh_argv_for_entry`); argv\[0\] is `ssh`.
    pub argv: Vec<String>,
    /// Stored credential to hand ssh via `SSH_ASKPASS`, if any.
    pub secret: Option<PendingSecret>,
    /// The jump hosts' own stored secrets, staged with `secret`.
    pub hops: Vec<HopSecret>,
}

/// Outcome of one OS probe; every command gets exactly one.
pub enum OsDetectEvent {
    /// A canonical OS id was detected for `host_id`.
    Detected { host_id: i64, os: String },
    /// The probe did not run to completion (connect or auth failure).
    Failed { host_id: i64 },
    /// The probe ran but its output maps to no known OS: asking again gives
    /// the same answer.
    Unrecognised { host_id: i64 },
}

/// How the probe is executed. Abstracted so tests can inject canned output
/// without spawning ssh.
pub trait ProbeRunner: Send {
    /// Run the probe for `argv` and return its stdout once the remote command
    /// ran, or `None` when it did not (spawn error, ssh's own failure).
    fn run(
        &self,
        argv: &[String],
        secret: Option<&PendingSecret>,
        hops: &[HopSecret],
    ) -> Option<String>;
}

/// Real probe: shells out to `ssh` with non-interactive options and a remote
/// command that dumps the OS release info.
pub struct SshProbeRunner;

impl ProbeRunner for SshProbeRunner {
    fn run(
        &self,
        argv: &[String],
        secret: Option<&PendingSecret>,
        hops: &[HopSecret],
    ) -> Option<String> {
        let (mut cmd, _askpass) = probe_command(argv, secret, hops).ok()??;
        remote_stdout(cmd.output().ok()?)
    }
}

/// The probe's stdout unless ssh itself failed (exit 255, or killed). Any
/// other status is the remote command's: a device with neither
/// `/etc/os-release` nor `uname` answers the same way every time.
fn remote_stdout(output: std::process::Output) -> Option<String> {
    if output.status.code().is_none_or(|code| code == 255) {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Build the probe `ssh` command for a session `argv`, with `secret` and the
/// hops' secrets staged through `SSH_ASKPASS`. `Ok(None)` when `argv` is not
/// ssh. The returned guard owns the staged secret file and must outlive the
/// child.
fn probe_command(
    argv: &[String],
    secret: Option<&PendingSecret>,
    hops: &[HopSecret],
) -> anyhow::Result<Option<(Command, Option<AskpassSecret>)>> {
    // mosh has no one-shot mode; a stored `remote_command` would run
    // instead of the probe.
    if argv.first().map(String::as_str) != Some("ssh") {
        return Ok(None);
    }
    let argv = crate::ssh::without_remote_command(argv);

    // Splice BatchMode-friendly options right after the program name and
    // append the remote command as the final argument. With no stored
    // secret there's no askpass to answer a prompt, so force BatchMode=yes:
    // ssh must fail fast instead of blocking on a /dev/tty password prompt
    // (which would write over the TUI and hang this single-threaded worker
    // forever, since ConnectTimeout only bounds the TCP connect).
    //
    // The probe runs once the interactive session has authenticated, so the
    // host key the user accepted there is known: `StrictHostKeyChecking=yes`
    // keeps the probe from ever recording a key on its own. A jump helper
    // does not inherit BatchMode, so the hops' own secrets come along.
    // `RemoteCommand=none` clears an alias's configured RemoteCommand, which
    // would otherwise make ssh refuse the probe command outright.
    let batchmode = if secret.is_some() || !hops.is_empty() {
        "BatchMode=no"
    } else {
        "BatchMode=yes"
    };
    let mut cmd = Command::new(&argv[0]);
    cmd.args([
        "-o",
        batchmode,
        "-o",
        "ConnectTimeout=8",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "RemoteCommand=none",
    ]);
    cmd.args(&argv[1..]);
    cmd.args(["--", "cat /etc/os-release 2>/dev/null || uname -s"]);

    // With BatchMode=no and no askpass, ssh would prompt on the TUI's
    // terminal: a staging failure stops the probe instead.
    let askpass = crate::cli::exec::stage_askpass(&mut cmd, secret, hops)?;
    Ok(Some((cmd, askpass)))
}

/// Spawn the OS-detection worker using the real [`SshProbeRunner`].
pub fn spawn_os_detect_worker() -> (Sender<OsDetectCmd>, Receiver<OsDetectEvent>) {
    spawn_os_detect_worker_with(SshProbeRunner)
}

/// Spawn the OS-detection worker with a custom [`ProbeRunner`] (test seam).
pub fn spawn_os_detect_worker_with<R: ProbeRunner + 'static>(
    runner: R,
) -> (Sender<OsDetectCmd>, Receiver<OsDetectEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<OsDetectCmd>();
    let (event_tx, event_rx) = mpsc::channel::<OsDetectEvent>();
    thread::spawn(move || {
        detect_loop(runner, cmd_rx, event_tx);
    });
    (cmd_tx, event_rx)
}

fn detect_loop<R: ProbeRunner>(
    runner: R,
    cmd_rx: Receiver<OsDetectCmd>,
    event_tx: Sender<OsDetectEvent>,
) {
    // The for-loop ends when the command Sender drops, self-terminating the
    // thread.
    for cmd in cmd_rx {
        let host_id = cmd.host_id;
        let event = match runner.run(&cmd.argv, cmd.secret.as_ref(), &cmd.hops) {
            None => OsDetectEvent::Failed { host_id },
            Some(out) => match parse_os(&out) {
                Some(os) => OsDetectEvent::Detected {
                    host_id,
                    os: os.to_string(),
                },
                None => OsDetectEvent::Unrecognised { host_id },
            },
        };
        if event_tx.send(event).is_err() {
            return; // Receiver dropped, exit thread
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockProbeRunner {
        output: Option<String>,
    }

    impl ProbeRunner for MockProbeRunner {
        fn run(
            &self,
            _argv: &[String],
            _secret: Option<&PendingSecret>,
            _hops: &[HopSecret],
        ) -> Option<String> {
            self.output.clone()
        }
    }

    #[test]
    fn detects_os_from_canned_release() {
        let runner = MockProbeRunner {
            output: Some(
                "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\nVERSION_ID=\"22.04\"\n".to_string(),
            ),
        };
        let (tx, rx) = spawn_os_detect_worker_with(runner);
        tx.send(OsDetectCmd {
            host_id: 42,
            argv: vec!["ssh".to_string(), "host".to_string()],
            secret: None,
            hops: Vec::new(),
        })
        .unwrap();
        drop(tx); // let the worker finish

        let ev = rx.recv().expect("expected a Detected event");
        match ev {
            OsDetectEvent::Detected { host_id, os } => {
                assert_eq!(host_id, 42);
                assert_eq!(os, "ubuntu");
            }
            _ => panic!("expected a Detected event"),
        }
        assert!(rx.recv().is_err(), "no further events after Sender drops");
    }

    #[test]
    fn only_ssh_failing_itself_fails_the_probe() {
        let run =
            |script: &str| remote_stdout(Command::new("sh").args(["-c", script]).output().unwrap());
        // The remote shell found neither command: an answer, unrecognised.
        assert_eq!(
            run("echo 'sh: uname: not found' >&2; exit 127"),
            Some(String::new())
        );
        assert_eq!(run("echo Linux; exit 1"), Some("Linux\n".into()));
        // Connect, host key or auth failure.
        assert_eq!(run("exit 255"), None);
        assert_eq!(run("kill -9 $$"), None);
    }

    /// Asked of the real ssh (`-G` resolves the argv, connects nowhere): the
    /// probe must not trust a new host key on its own, and must not collide
    /// with an alias's configured `RemoteCommand`.
    #[test]
    fn probe_argv_is_strict_and_clears_config_remote_command() {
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
            "Host dev-lab\n    HostName 192.0.2.8\n    RemoteCommand tmux attach\n    StrictHostKeyChecking accept-new"
        )
        .unwrap();
        drop(f);

        let argv = vec!["ssh".to_string(), "dev-lab".to_string()];
        let (cmd, _) = probe_command(&argv, None, &[]).unwrap().unwrap();
        let out = Command::new("ssh")
            .arg("-F")
            .arg(&cfg)
            .arg("-G")
            .args(cmd.get_args())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ssh refused the probe argv: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let resolved = String::from_utf8_lossy(&out.stdout);
        assert!(
            resolved.lines().any(|l| l == "stricthostkeychecking true"),
            "probe must check host keys strictly:\n{resolved}"
        );
    }

    #[test]
    fn probe_refuses_to_run_when_the_secret_cannot_be_staged() {
        // A line break cannot be staged; the probe must not spawn ssh with
        // BatchMode=no and nothing to answer the prompt.
        let argv = vec!["ssh".to_string(), "dev-lab".to_string()];
        let secret = PendingSecret::Password("a\nb".to_string());
        assert!(probe_command(&argv, Some(&secret), &[]).is_err());
    }

    #[test]
    fn non_ssh_argv_is_not_probed() {
        let argv = vec!["mosh".to_string(), "dev-lab".to_string()];
        assert!(probe_command(&argv, None, &[]).unwrap().is_none());
    }

    #[test]
    fn probe_failure_emits_failed() {
        let runner = MockProbeRunner { output: None };
        let (tx, rx) = spawn_os_detect_worker_with(runner);
        tx.send(OsDetectCmd {
            host_id: 7,
            argv: vec!["ssh".to_string(), "host".to_string()],
            secret: None,
            hops: Vec::new(),
        })
        .unwrap();
        drop(tx);

        // Without a terminal event the caller's inflight marker is never
        // cleared and the host is never probed again.
        assert!(matches!(
            rx.recv(),
            Ok(OsDetectEvent::Failed { host_id: 7 })
        ));
        assert!(rx.recv().is_err(), "one event per command");
    }

    #[test]
    fn unrecognised_output_emits_unrecognised() {
        let runner = MockProbeRunner {
            output: Some("some totally unrelated banner text\n".to_string()),
        };
        let (tx, rx) = spawn_os_detect_worker_with(runner);
        tx.send(OsDetectCmd {
            host_id: 1,
            argv: vec!["ssh".to_string(), "host".to_string()],
            secret: None,
            hops: Vec::new(),
        })
        .unwrap();
        drop(tx);

        // Not a failure: the same host gives the same output next time.
        assert!(matches!(
            rx.recv(),
            Ok(OsDetectEvent::Unrecognised { host_id: 1 })
        ));
        assert!(rx.recv().is_err(), "one event per command");
    }
}
