//! The team device key reaches ssh only through a private `ssh-agent` (design 4.5): the key is
//! loaded with `ssh-add -` from stdin, never from a file, and the agent's whole process group is
//! killed when the closure returns, errs or panics, and when this process dies. Without
//! `ssh-agent` the stated downgrade is a 0600 key file in a 0700 directory on tmpfs, removed when
//! the closure ends.
//!
//! This module also holds the one hardened ssh argv and the one ssh runner that every team
//! connection uses (round, claim door, invite dial).

use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::Engine;
use zeroize::Zeroizing;

use crate::sync::client::TransportError;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::transport::{Conn, Limits};

/// The user every team connection logs in as on the Hub.
const HUB_USER: &str = "hub";
/// Context of the ssh keys derived from an invite or claim seed.
const SSH_SEED_CONTEXT: &str = "sshub/team/ssh-seed/v1";
/// How long the agent socket may take to appear.
const SOCKET_WAIT: Duration = Duration::from_secs(5);
/// `ssh-add -t`: a round is at most `ROUND_TIMEOUT_SECS`; the extra covers hello and cleanup.
const KEY_LIFETIME_EXTRA_SECS: u64 = 30;

/// What one ssh needs to use the loaded key. In the tmpfs fallback `sock` is `none` (so
/// `IdentityAgent=none` is valid) and `pub_file` is the private key file itself.
#[derive(Debug, Clone)]
pub struct AgentEnv {
    pub sock: PathBuf,
    pub pub_file: PathBuf,
    pub dir: PathBuf,
    pub env: Vec<(String, String)>,
}

/// Where the programs and the tmpfs live; tests point it at fakes and a tempdir.
pub(crate) struct Tools {
    pub agent: PathBuf,
    pub add: PathBuf,
    /// tmpfs base for the 0700 directory. `None`: no tmpfs on this machine.
    pub runtime: Option<PathBuf>,
}

impl Tools {
    fn system() -> Tools {
        let tmpfs = |p: PathBuf| p.is_dir().then_some(p);
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .and_then(|v| tmpfs(PathBuf::from(v)))
            .or_else(|| tmpfs(PathBuf::from("/dev/shm")));
        Tools {
            agent: "ssh-agent".into(),
            add: "ssh-add".into(),
            runtime,
        }
    }
}

/// Run `f` with `key` loaded into a private agent that exists only for the call.
pub fn with_key<T>(key: &DeviceIdentity, f: impl FnOnce(&AgentEnv) -> Result<T>) -> Result<T> {
    with_key_in(key, &Tools::system(), f)
}

pub(crate) fn with_key_in<T>(
    key: &DeviceIdentity,
    tools: &Tools,
    f: impl FnOnce(&AgentEnv) -> Result<T>,
) -> Result<T> {
    let seed = key.ed25519_seed();
    let pem = Zeroizing::new(ed25519_openssh_private(&seed));
    let public = key.public().ed25519_pub;
    // The agent socket may live in any private directory; the fallback key file may not.
    let base = tools.runtime.clone().unwrap_or_else(std::env::temp_dir);
    // The directory is created 0700 (tempfile's default follows the umask) and removed, with anything
    // in it, on drop.
    let dir = tempfile::Builder::new()
        .prefix("sshub-agent-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&base)
        .context("create the private agent directory")?;
    let pub_file = dir.path().join("key.pub");
    std::fs::write(&pub_file, public_line(&public)).context("write the public key")?;

    match AgentGuard::start(tools, dir.path()) {
        Ok(guard) => {
            let sock = dir.path().join("agent.sock");
            let lifetime = crate::sync::limits::ROUND_TIMEOUT_SECS + KEY_LIFETIME_EXTRA_SECS;
            add_key(tools, &sock, &pem, lifetime)?;
            let env = AgentEnv {
                sock: sock.clone(),
                pub_file,
                dir: dir.path().to_path_buf(),
                env: vec![("SSH_AUTH_SOCK".into(), sock.display().to_string())],
            };
            let out = f(&env);
            drop(guard); // kills the group; the directory goes after it
            out
        }
        Err(StartError::Missing) => {
            if tools.runtime.is_none() {
                bail!("no ssh-agent and no tmpfs for a key file: install openssh-client or set XDG_RUNTIME_DIR");
            }
            let key_file = dir.path().join("key");
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&key_file)
                .context("write the key file")?;
            file.write_all(&pem).context("write the key file")?;
            drop(file);
            let env = AgentEnv {
                sock: PathBuf::from("none"),
                pub_file: key_file,
                dir: dir.path().to_path_buf(),
                env: Vec::new(),
            };
            f(&env) // `dir` drops after this, removing the key file
        }
        Err(StartError::Other(e)) => Err(e),
    }
}

enum StartError {
    /// The program is not installed: the stated downgrade applies.
    Missing,
    Other(anyhow::Error),
}

/// The agent process in its own session; dropping it kills the whole group and reaps it.
struct AgentGuard {
    child: Child,
}

impl AgentGuard {
    fn start(tools: &Tools, dir: &Path) -> Result<AgentGuard, StartError> {
        let sock = dir.join("agent.sock");
        let mut cmd = Command::new(&tools.agent);
        cmd.arg("-D")
            .arg("-a")
            .arg(&sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: only async-signal-safe calls (setsid, prctl, getppid, _exit) between fork and
        // exec. PDEATHSIG is tied to the spawning thread, which outlives `with_key_in`.
        unsafe {
            cmd.pre_exec(move || {
                // Its own session and group, so one kill reaches the agent and anything it forks.
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0,
                    0,
                    0,
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StartError::Missing),
            Err(e) => {
                return Err(StartError::Other(
                    anyhow::Error::new(e).context("start ssh-agent"),
                ))
            }
        };
        let mut guard = AgentGuard { child };
        let until = Instant::now() + SOCKET_WAIT;
        while !sock.exists() {
            if let Ok(Some(status)) = guard.child.try_wait() {
                return Err(StartError::Other(anyhow::anyhow!(
                    "ssh-agent exited at start ({status})"
                )));
            }
            if Instant::now() >= until {
                return Err(StartError::Other(anyhow::anyhow!(
                    "ssh-agent did not create its socket"
                )));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(guard)
    }
}

impl Drop for AgentGuard {
    fn drop(&mut self) {
        // SAFETY: killpg on the group this guard created with setsid; pid is our own child.
        unsafe {
            libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

/// `ssh-add -t <secs> -`: the key travels over stdin only.
fn add_key(tools: &Tools, sock: &Path, pem: &[u8], lifetime_secs: u64) -> Result<()> {
    let mut child = Command::new(&tools.add)
        .arg("-t")
        .arg(lifetime_secs.to_string())
        .arg("-")
        .env("SSH_AUTH_SOCK", sock)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("start ssh-add")?;
    child
        .stdin
        .take()
        .context("ssh-add has no stdin")?
        .write_all(pem)
        .context("give the key to ssh-add")?;
    let out = child.wait_with_output().context("wait for ssh-add")?;
    if !out.status.success() {
        bail!(
            "ssh-add refused the key: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s);
}

fn public_blob(public: &[u8; 32]) -> Vec<u8> {
    let mut blob = Vec::new();
    put_str(&mut blob, b"ssh-ed25519");
    put_str(&mut blob, public);
    blob
}

/// The one line of a `.pub` file.
fn public_line(public: &[u8; 32]) -> String {
    format!(
        "ssh-ed25519 {} sshub-team\n",
        base64::engine::general_purpose::STANDARD.encode(public_blob(public))
    )
}

/// An unencrypted OpenSSH private key (`openssh-key-v1`) for an Ed25519 seed, for `ssh-add -`.
pub(crate) fn ed25519_openssh_private(seed32: &[u8; 32]) -> Vec<u8> {
    let signing = ed25519_dalek::SigningKey::from_bytes(seed32);
    let public = signing.verifying_key().to_bytes();
    let mut private = Zeroizing::new(Vec::new());
    // Both check words are equal: that is how a reader knows the (absent) passphrase was right.
    private.extend_from_slice(&[0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a]);
    put_str(&mut private, b"ssh-ed25519");
    put_str(&mut private, &public);
    let mut pair = Zeroizing::new(seed32.to_vec());
    pair.extend_from_slice(&public);
    put_str(&mut private, &pair);
    put_str(&mut private, b"sshub-team");
    let mut pad = 1u8;
    while private.len() % 8 != 0 {
        private.push(pad);
        pad += 1;
    }
    let mut body = Zeroizing::new(Vec::new());
    body.extend_from_slice(b"openssh-key-v1\0");
    put_str(&mut body, b"none");
    put_str(&mut body, b"none");
    put_str(&mut body, b"");
    body.extend_from_slice(&1u32.to_be_bytes());
    put_str(&mut body, &public_blob(&public));
    put_str(&mut body, &private);
    let b64 = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(&*body));
    let mut pem = Vec::new();
    pem.extend_from_slice(b"-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for line in b64.as_bytes().chunks(70) {
        pem.extend_from_slice(line);
        pem.push(b'\n');
    }
    pem.extend_from_slice(b"-----END OPENSSH PRIVATE KEY-----\n");
    pem
}

/// The identity an invite or claim seed stands for; its Ed25519 public key is what the Hub's
/// door line names, and `with_key` of it is the ssh key that opens that door.
pub fn identity_from_seed(seed: &[u8; 32]) -> DeviceIdentity {
    DeviceIdentity::from_seed(seed, SSH_SEED_CONTEXT)
}

/// `host:port` or `[v6]:port` into (host, port). A bare host gets 22.
fn split_addr(addr: &str) -> (&str, &str) {
    let (host, port) = match addr.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p),
        _ => (addr, "22"),
    };
    (host.trim_start_matches('[').trim_end_matches(']'), port)
}

/// The ssh argv of every team connection. The option block is exact (plan H3); what follows it
/// only names the key file, port, target and command. Nothing from the user's ssh config, agent,
/// control sockets or proxies can reach the connection, and nothing can prompt.
pub(crate) fn hardened_argv(
    addr: &str,
    agent: &AgentEnv,
    known_hosts: &Path,
    remote_command: &str,
) -> Vec<String> {
    let (host, port) = split_addr(addr);
    let mut argv: Vec<String> = ["ssh", "-F", "/dev/null"].map(String::from).into();
    let mut opt = |o: String| {
        argv.push("-o".into());
        argv.push(o);
    };
    opt("IdentitiesOnly=yes".into());
    opt(format!("IdentityAgent={}", agent.sock.display()));
    opt(format!("UserKnownHostsFile={}", known_hosts.display()));
    opt("StrictHostKeyChecking=yes".into());
    opt("BatchMode=yes".into());
    opt("ForwardAgent=no".into());
    opt("ClearAllForwardings=yes".into());
    opt("ControlMaster=no".into());
    opt("ControlPath=none".into());
    opt("ProxyCommand=none".into());
    opt("ServerAliveInterval=5".into());
    opt("ServerAliveCountMax=2".into());
    opt("ConnectTimeout=4".into());
    // IdentitiesOnly offers only agent keys that match an identity file: the .pub names ours.
    argv.extend(["-i".into(), agent.pub_file.display().to_string()]);
    argv.extend(["-p".into(), port.into(), "-T".into()]);
    argv.push(format!("{HUB_USER}@{host}"));
    argv.push("--".into());
    argv.push(remote_command.into());
    argv
}

/// Spawn `argv` and run `f` over its pipes. A watchdog kills the child when the hello misses
/// `limits.hello` or the round passes `limits.round`. Same semantics as `SshTransport::run`:
/// no hello is `Offline`, a failure after it is `Failed`.
pub(crate) fn run_ssh<T>(
    argv: Vec<String>,
    cancel: &Arc<AtomicBool>,
    limits: Limits,
    f: impl FnOnce(&mut Conn) -> Result<T>,
) -> Result<T, TransportError> {
    run_ssh_detail(argv, cancel, limits, f).map_err(|e| e.error)
}

/// A dial that did not complete: the transport verdict, and whether ssh ended with status 0 before any
/// hello. A forced command that prints plain text and exits (the Hub's goodbye door for a cut device) is
/// exactly that; an outage exits 255 and a refused key 255, so this is the typed signal for the door.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialError {
    pub error: TransportError,
    pub exited_clean_without_hello: bool,
}

impl From<TransportError> for DialError {
    fn from(error: TransportError) -> Self {
        Self {
            error,
            exited_clean_without_hello: false,
        }
    }
}

pub(crate) fn run_ssh_detail<T>(
    argv: Vec<String>,
    cancel: &Arc<AtomicBool>,
    limits: Limits,
    f: impl FnOnce(&mut Conn) -> Result<T>,
) -> Result<T, DialError> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| TransportError::Offline(format!("spawn ssh: {e}")))?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let child = Arc::new(Mutex::new(child));

    let stderr_thread = thread::spawn(move || {
        let mut stderr = stderr;
        let mut head = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut head);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink()); // never block ssh on a full pipe
        String::from_utf8_lossy(&head).into_owned()
    });

    let mut conn = Conn::new(stdout, stdin, limits, cancel.clone());
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let watchdog = {
        let (child, hello_seen) = (child.clone(), conn.hello_flag());
        thread::spawn(move || {
            let kill = || {
                if let Ok(mut c) = child.lock() {
                    let _ = c.kill();
                }
            };
            if let Err(RecvTimeoutError::Timeout) = stop_rx.recv_timeout(limits.hello) {
                if !hello_seen.load(std::sync::atomic::Ordering::SeqCst) {
                    return kill();
                }
                if let Err(RecvTimeoutError::Timeout) =
                    stop_rx.recv_timeout(limits.round.saturating_sub(limits.hello))
                {
                    kill();
                }
            }
        })
    };

    let result = f(&mut conn);
    let hello_seen = conn.hello_seen();
    drop(conn); // closes ssh's stdin: the peer sees end of input

    let _ = stop_tx.send(());
    let _ = watchdog.join();
    let status = reap(&child);
    let err = stderr_thread.join().unwrap_or_default();

    result.map_err(|e| {
        let mut reason = format!("{e:#}");
        if let Some(first) = err.lines().next().map(str::trim).filter(|l| !l.is_empty()) {
            reason.push_str(&format!(" | ssh stderr: {first}"));
        }
        if err.contains("Host key verification failed")
            || err.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        {
            reason.push_str(" | the Hub's host key does not match the one pinned for this team");
        }
        reason.push_str(&format!(" | exit {status:?}"));
        let error = if hello_seen {
            TransportError::Failed(reason)
        } else {
            TransportError::Offline(reason)
        };
        DialError {
            error,
            exited_clean_without_hello: !hello_seen && status == Some(0),
        }
    })
}

/// Give the child a moment to exit on its own after its stdin closed, then make sure.
fn reap(child: &Mutex<Child>) -> Option<i32> {
    let Ok(mut c) = child.lock() else { return None };
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        if let Ok(Some(status)) = c.try_wait() {
            return status.code();
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = c.kill();
    c.wait().ok().and_then(|s| s.code())
}

/// Run `argv` and return up to `max` bytes of its stdout as text, for the goodbye door (fixed
/// text, not frames). Killed after `within`.
pub(crate) fn run_ssh_text(argv: Vec<String>, max: u64, within: Duration) -> Result<String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn ssh")?;
    let stdout = child.stdout.take().expect("piped");
    let reader = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.take(max).read_to_end(&mut text);
        text
    });
    let until = Instant::now() + within;
    while child.try_wait().context("wait for ssh")?.is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let text = reader.join().unwrap_or_default();
    Ok(String::from_utf8_lossy(&text).into_owned())
}
