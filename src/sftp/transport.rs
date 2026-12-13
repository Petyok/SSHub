//! SFTP transport abstraction + the concrete libssh2 (`ssh2` crate) backend.
//!
//! The worker ([`super::worker`]) drives a [`SftpTransport`]; the trait exists
//! so the worker (and any future backend) is testable against a fake. The real
//! implementation, [`Ssh2Transport`], owns an `ssh2::Session` + `ssh2::Sftp`
//! and implements the app's trust-on-first-use (TOFU) host-key policy: an
//! unknown key is recorded and accepted, only a *changed* key is refused.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ssh2::{CheckResult, KnownHostFileKind, KnownHostKeyFormat, Session};

use super::model::FileEntry;
use crate::session::PendingSecret;
use crate::ssh::agent::AgentInfo;
use crate::ssh::SshHost;

/// Behaviour every SFTP backend exposes to the worker. All calls are blocking.
pub trait SftpTransport {
    /// Establish the TCP connection, handshake, verify the host key (TOFU) and
    /// authenticate. Must be called once before any other method.
    fn connect(&mut self) -> Result<()>;

    /// List a remote directory. Names are file names only (no path).
    fn list_dir(&mut self, path: &Path) -> Result<Vec<FileEntry>>;

    /// Download `remote` to `local`, reporting `(transferred, total)` as it goes.
    /// `progress` returning false aborts the transfer (an error, `local` untouched).
    fn download(
        &mut self,
        remote: &Path,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<()>;

    /// Upload `local` to `remote`, reporting `(transferred, total)` as it goes.
    /// `progress` returning false aborts the transfer (an error, `remote` untouched).
    fn upload(
        &mut self,
        local: &Path,
        remote: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<()>;

    /// Remove a remote path. A file is unlinked; a directory is removed
    /// recursively (contents first, then the directory itself).
    /// Follow-symlink stat: `(is_dir, size)` of the resolved target. Transfer
    /// planning uses it to classify symlinks — a symlink-to-file transfers
    /// with the target's size, symlink-to-dir and broken links are skipped.
    fn stat(&mut self, path: &Path) -> Result<(bool, u64)>;

    fn remove(&mut self, path: &Path, is_dir: bool) -> Result<()>;

    /// Create a remote directory (mode 0755).
    fn mkdir(&mut self, path: &Path) -> Result<()>;

    /// Rename / move a remote path. Fails if `to` already exists.
    fn rename(&mut self, from: &Path, to: &Path) -> Result<()>;

    /// Set the permission bits of a remote path (chmod).
    fn chmod(&mut self, path: &Path, mode: u32) -> Result<()>;
}

/// Whether reaching `host` needs a ProxyJump, which this transport cannot
/// chain. `none` is OpenSSH's explicit "connect directly" (it cancels an
/// inherited jump), so it is no jump at all.
pub fn needs_proxy_jump(host: &SshHost) -> bool {
    host.proxy_jump
        .as_deref()
        .is_some_and(|j| !crate::map::is_jump_none(j))
}

/// Chunk size for streaming transfers (also the progress throttle granularity).
const CHUNK: usize = 64 * 1024;

/// Limit for any single blocking libssh2 call (handshake, auth, one read or
/// write). A stalled server then fails the call instead of holding the worker,
/// and the transfer it was serving, forever.
const IO_TIMEOUT_MS: u32 = 30_000;

/// The same limit while connecting. Authentication through an agent is one
/// call that includes the agent's own wait (a key touch, a confirmation or a
/// passphrase dialog), so it gets more room than a single read.
const CONNECT_TIMEOUT_MS: u32 = 120_000;

/// A call ran into [`IO_TIMEOUT_MS`], so the session was closed. libssh2 does
/// not reset its per-request state on a timeout: the next call of the same kind
/// would pick up the stalled request's reply instead of sending its own. The
/// session is therefore never used again, and the worker stops the run.
#[derive(Debug)]
pub struct SessionLost;

impl std::fmt::Display for SessionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server stopped answering and the SFTP session was closed; reconnect")
    }
}

impl std::error::Error for SessionLost {}

/// Whether `e` means the session is gone (see [`SessionLost`]).
pub fn session_lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<SessionLost>().is_some() || e.chain().any(is_timeout)
}

/// libssh2's API timeout. Its file handles turn it into a bare `io::Error`
/// that a local file could return too, so those are recorded where they are
/// read or written ([`Remote::note_io`]), not recognised here.
fn is_timeout(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<ssh2::Error>()
        .is_some_and(|s| s.code() == ssh2::ErrorCode::Session(LIBSSH2_ERROR_TIMEOUT))
}

/// `LIBSSH2_ERROR_TIMEOUT` from libssh2.h.
const LIBSSH2_ERROR_TIMEOUT: std::os::raw::c_int = -9;

/// The SFTP handle for one transport call. Records a timeout even from calls
/// whose error is otherwise ignored (cleanup, best-effort stats), so the
/// session is still retired.
struct Remote<'a> {
    sftp: &'a ssh2::Sftp,
    timed_out: Cell<bool>,
}

impl Remote<'_> {
    fn note<T>(&self, r: Result<T, ssh2::Error>) -> Result<T, ssh2::Error> {
        if let Err(e) = &r {
            if is_timeout(e) {
                self.timed_out.set(true);
            }
        }
        r
    }

    /// [`note`](Self::note) for a read or write on an SFTP file handle.
    fn note_io<T>(&self, r: std::io::Result<T>) -> std::io::Result<T> {
        if r.as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
        {
            self.timed_out.set(true);
        }
        r
    }
}

/// An SFTP file read through [`Remote::note_io`].
struct NotedRead<'r, 'a> {
    r: &'r Remote<'a>,
    file: &'r mut ssh2::File,
}

impl Read for NotedRead<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.r.note_io(self.file.read(buf))
    }
}

/// libssh2-backed transport over `ssh2::Session` / `ssh2::Sftp`.
pub struct Ssh2Transport {
    host: SshHost,
    secret: Option<PendingSecret>,
    agent: AgentInfo,
    session: Option<Session>,
    sftp: Option<ssh2::Sftp>,
    /// Set once a call timed out; every later call fails with [`SessionLost`].
    lost: bool,
    /// The call limit in force as each connect phase started.
    #[cfg(test)]
    phase_timeouts: Vec<(&'static str, u32)>,
}

impl Ssh2Transport {
    /// Build a transport for `host`. `secret` is the stored password/passphrase
    /// (if any) and `agent` describes the running ssh-agent (for agent auth).
    /// Nothing connects until [`connect`](SftpTransport::connect) is called.
    pub fn new(host: SshHost, secret: Option<PendingSecret>, agent: AgentInfo) -> Self {
        Self {
            host,
            secret,
            agent,
            session: None,
            sftp: None,
            lost: false,
            #[cfg(test)]
            phase_timeouts: Vec::new(),
        }
    }

    /// Effective remote host:port, applying the SshHost fallbacks (host.rs:64).
    fn address(&self) -> (String, u16) {
        let host = self
            .host
            .hostname
            .clone()
            .unwrap_or_else(|| self.host.name.clone());
        let port = self.host.port.unwrap_or(22);
        (host, port)
    }

    /// Username for auth: the host's `user`, else `$USER`, else `root`.
    fn username(&self) -> String {
        self.host
            .user
            .clone()
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "root".to_string())
    }

    /// Path to `~/.ssh/known_hosts`.
    fn known_hosts_path() -> PathBuf {
        crate::known_hosts::known_hosts_path()
    }

    /// Run one operation on the SFTP handle. If any call in it timed out, the
    /// session is retired (see [`SessionLost`]) and a failure says so.
    fn with_sftp<T>(&mut self, op: impl FnOnce(&Remote) -> Result<T>) -> Result<T> {
        if self.lost {
            return Err(anyhow!(SessionLost));
        }
        let Some(sftp) = self.sftp.as_ref() else {
            return Err(anyhow!("SFTP subsystem not opened"));
        };
        let remote = Remote {
            sftp,
            timed_out: Cell::new(false),
        };
        let r = op(&remote);
        let lost = remote.timed_out.get() || r.as_ref().err().is_some_and(session_lost);
        if !lost {
            return r;
        }
        // Closing still talks to the server; do not wait the full timeout for
        // one that has stopped answering.
        if let Some(session) = self.session.as_ref() {
            session.set_timeout(1_000);
        }
        self.sftp = None;
        self.session = None;
        self.lost = true;
        // A result that did land (only cleanup timed out) still stands.
        r.map_err(|e| e.context(SessionLost))
    }

    /// Host-key algorithms already recorded in known_hosts for this host
    /// (via `ssh-keygen -F`, so hashed entries work). None → nothing known (TOFU).
    fn known_hostkey_prefs(host: &str, port: u16) -> Option<String> {
        let name = if port == 22 {
            host.to_string()
        } else {
            format!("[{host}]:{port}")
        };
        let out = std::process::Command::new("ssh-keygen")
            .arg("-F")
            .arg(&name)
            .arg("-f")
            .arg(Self::known_hosts_path())
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut algs: Vec<&str> = Vec::new();
        for e in crate::known_hosts::parse_known_hosts(&text) {
            if e.marker.is_some() {
                continue;
            }
            let t: &[&str] = match e.key_type.as_str() {
                "ssh-rsa" => &["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"],
                "ssh-ed25519" => &["ssh-ed25519"],
                "ecdsa-sha2-nistp256" => &["ecdsa-sha2-nistp256"],
                "ecdsa-sha2-nistp384" => &["ecdsa-sha2-nistp384"],
                "ecdsa-sha2-nistp521" => &["ecdsa-sha2-nistp521"],
                _ => &[],
            };
            for a in t {
                if !algs.contains(a) {
                    algs.push(a);
                }
            }
        }
        (!algs.is_empty()).then(|| algs.join(","))
    }

    /// Trust-on-first-use host-key verification. Mirrors the app's
    /// `StrictHostKeyChecking=accept-new`: an unknown key is recorded + accepted,
    /// only a *changed* key is refused (possible MITM).
    fn verify_host_key(session: &Session, host: &str, port: u16) -> Result<()> {
        let (key, key_type) = session
            .host_key()
            .ok_or_else(|| anyhow!("server did not present a host key"))?;

        let mut known = session
            .known_hosts()
            .context("failed to open known_hosts tracker")?;

        let path = Self::known_hosts_path();
        // Missing/empty known_hosts is fine — every host is then "not found"
        // and gets recorded below. Only surface real read errors.
        if path.exists() {
            known
                .read_file(&path, KnownHostFileKind::OpenSSH)
                .with_context(|| format!("failed to read {}", path.display()))?;
        }

        match known.check_port(host, port, key) {
            CheckResult::Match => Ok(()),
            CheckResult::Mismatch => Err(anyhow!(
                "remote host key changed - possible MITM; verify before connecting"
            )),
            CheckResult::NotFound => {
                // Trust on first use. Append the entry ourselves rather than
                // libssh2 write_file, which rewrites the whole file and would
                // silently drop lines it can't parse (@cert-authority, @revoked,
                // certificate entries, unsupported key types).
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match keytype_name(key_type) {
                    Some(kt_name) => {
                        let existing = std::fs::read(&path).unwrap_or_default();
                        let line = known_hosts_entry(host, port, kt_name, key, &existing);
                        let mut f = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)
                            .with_context(|| format!("failed to open {}", path.display()))?;
                        f.write_all(line.as_bytes())
                            .with_context(|| format!("failed to append to {}", path.display()))?;
                    }
                    None => {
                        // Unknown key type we can't format — fall back to libssh2.
                        let fmt = KnownHostKeyFormat::from(key_type);
                        known
                            .add(host, key, "added by sshub (TOFU)", fmt)
                            .context("failed to record new host key")?;
                        known
                            .write_file(&path, KnownHostFileKind::OpenSSH)
                            .with_context(|| format!("failed to write {}", path.display()))?;
                    }
                }
                Ok(())
            }
            CheckResult::Failure => Err(anyhow!("host key check failed")),
        }
    }

    /// Run the auth handshake per the available credential.
    fn authenticate(&self) -> Result<()> {
        let session = self.session.as_ref().unwrap();
        let user = self.username();

        match &self.secret {
            // A stored passphrase means "unlock this private key file".
            Some(PendingSecret::Passphrase(pass)) => {
                let key_path = self.host.identity_file.as_ref().ok_or_else(|| {
                    anyhow!("a passphrase is stored but no identity file is configured")
                })?;
                let key_path = crate::app::shellexpand_home(key_path);
                session
                    .userauth_pubkey_file(&user, None, &key_path, Some(pass))
                    .context("public-key authentication failed")?;
            }
            // A stored password → password auth.
            Some(PendingSecret::Password(pw)) => {
                session
                    .userauth_password(&user, pw)
                    .context("password authentication failed")?;
            }
            // No stored secret: try the ssh-agent, then an unencrypted identity
            // file, before giving up (interactive prompts aren't possible here).
            None => {
                let mut ok = false;
                if self.agent.socket_path.is_some() {
                    ok = session.userauth_agent(&user).is_ok() && session.authenticated();
                }
                if !ok {
                    if let Some(key_path) = self.host.identity_file.as_ref() {
                        let key_path = crate::app::shellexpand_home(key_path);
                        ok = session
                            .userauth_pubkey_file(&user, None, &key_path, None)
                            .is_ok()
                            && session.authenticated();
                    }
                }
                if !ok {
                    return Err(anyhow!(
                        "authentication failed: no stored password/passphrase, ssh-agent, or usable unencrypted key"
                    ));
                }
            }
        }

        if !session.authenticated() {
            return Err(anyhow!("authentication did not complete"));
        }
        Ok(())
    }
}

impl SftpTransport for Ssh2Transport {
    fn connect(&mut self) -> Result<()> {
        if needs_proxy_jump(&self.host) {
            return Err(anyhow!("SFTP via ProxyJump isn't supported yet"));
        }

        let (host, port) = self.address();
        // Resolve + connect with a timeout so an unreachable host fails fast: a
        // bare TcpStream::connect can hang for a minute+ on a firewalled address.
        let addr = (host.as_str(), port)
            .to_socket_addrs()
            .with_context(|| format!("could not resolve {host}:{port}"))?
            .next()
            .ok_or_else(|| anyhow!("no address found for {host}:{port}"))?;
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
            .with_context(|| format!("could not connect to {host}:{port}"))?;
        let mut session = Session::new().context("failed to create SSH session")?;
        session.set_timeout(CONNECT_TIMEOUT_MS);
        if let Some(prefs) = Self::known_hostkey_prefs(&host, port) {
            // libssh2 reports Mismatch when the negotiated key type differs
            // from the stored one; ask the server for the type we already trust.
            // Best effort: on failure fall back to the default negotiation.
            let _ = session.method_pref(ssh2::MethodType::HostKey, &prefs);
        }
        session.set_tcp_stream(tcp);
        #[cfg(test)]
        self.phase_timeouts.push(("handshake", session.timeout()));
        session.handshake().context("SSH handshake failed")?;

        Self::verify_host_key(&session, &host, port)?;

        self.session = Some(session);
        #[cfg(test)]
        self.phase_timeouts
            .push(("auth", self.session.as_ref().unwrap().timeout()));
        self.authenticate()?;

        let sftp = self
            .session
            .as_ref()
            .unwrap()
            .sftp()
            .context("failed to open SFTP subsystem")?;
        self.session.as_ref().unwrap().set_timeout(IO_TIMEOUT_MS);
        self.sftp = Some(sftp);
        Ok(())
    }

    fn list_dir(&mut self, path: &Path) -> Result<Vec<FileEntry>> {
        let raw = self.with_sftp(|r| {
            r.sftp
                .readdir(path)
                .with_context(|| format!("failed to list {}", path.display()))
        })?;

        let mut entries: Vec<FileEntry> = raw
            .into_iter()
            .filter_map(|(p, stat)| {
                let name = p.file_name()?.to_string_lossy().to_string();
                if name.is_empty() || name == "." || name == ".." {
                    return None;
                }
                Some(FileEntry {
                    name,
                    is_dir: stat.is_dir(),
                    size: stat.size.unwrap_or(0),
                    is_symlink: is_symlink(&stat),
                    // Low 12 bits: permission + setuid/setgid/sticky.
                    perm: stat.perm.map(|p| p & 0o7777),
                })
            })
            .collect();

        // Directories first, then case-insensitive by name.
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    fn download(
        &mut self,
        remote: &Path,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        self.with_sftp(|r| download_with(r, remote, local, progress))
    }

    fn upload(
        &mut self,
        local: &Path,
        remote: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        self.with_sftp(|r| upload_with(r, local, remote, &temp_sibling(remote), progress))
    }

    fn stat(&mut self, path: &Path) -> Result<(bool, u64)> {
        let st = self.with_sftp(|r| {
            r.sftp
                .stat(path)
                .with_context(|| format!("failed to stat {}", path.display()))
        })?;
        Ok((st.is_dir(), st.size.unwrap_or(0)))
    }

    fn remove(&mut self, path: &Path, is_dir: bool) -> Result<()> {
        self.with_sftp(|r| {
            if is_dir {
                remove_dir_recursive(r.sftp, path)
            } else {
                r.sftp
                    .unlink(path)
                    .with_context(|| format!("failed to delete {}", path.display()))
            }
        })
    }

    fn mkdir(&mut self, path: &Path) -> Result<()> {
        self.with_sftp(|r| {
            r.sftp
                .mkdir(path, 0o755)
                .with_context(|| format!("failed to create {}", path.display()))
        })
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<()> {
        // libssh2 speaks SFTP v3, which has no rename flags: whether a rename
        // onto an existing name fails is the server's choice (OpenSSH refuses).
        // Empty flags state the intent if flags are ever sent; `None` would ask
        // for OVERWRITE.
        self.with_sftp(|r| {
            r.sftp
                .rename(from, to, Some(ssh2::RenameFlags::empty()))
                .with_context(|| format!("failed to rename {} to {}", from.display(), to.display()))
        })
    }

    fn chmod(&mut self, path: &Path, mode: u32) -> Result<()> {
        let stat = ssh2::FileStat {
            size: None,
            uid: None,
            gid: None,
            perm: Some(mode),
            atime: None,
            mtime: None,
        };
        self.with_sftp(|r| {
            r.sftp
                .setstat(path, stat)
                .with_context(|| format!("failed to chmod {} to {:o}", path.display(), mode))
        })
    }
}

/// Download `remote` to `local` through a sibling temp (see `SftpTransport::download`).
fn download_with(
    r: &Remote,
    remote: &Path,
    local: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    let mut remote_file = r
        .sftp
        .open(remote)
        .with_context(|| format!("failed to open remote {}", remote.display()))?;
    let total = r
        .note(remote_file.stat())
        .ok()
        .and_then(|s| s.size)
        .unwrap_or(0);
    if r.timed_out.get() {
        anyhow::bail!("timed out reading the size of {}", remote.display());
    }

    if let Some(parent) = local.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = temp_sibling(local);
    let mut src = NotedRead {
        r,
        file: &mut remote_file,
    };
    let saved = save_via_temp(&mut src, total, remote, local, &tmp, progress);
    // `Drop` would close it too but discard the result, so a close that timed
    // out would go unrecorded. The download stands either way.
    let _ = r.note(remote_file.close());
    saved
}

/// Stream `src` (`total` bytes, read from `remote`) to `local` through `tmp`, then
/// rename over the destination on success: an aborted or failed transfer never
/// truncates an existing local file.
fn save_via_temp(
    src: &mut dyn Read,
    total: u64,
    remote: &Path,
    local: &Path,
    tmp: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    // Created outside the cleanup scope below: if the name is somehow taken,
    // that file is not ours to remove.
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)
        .with_context(|| format!("failed to create local {}", tmp.display()))?;
    let stream = (|| -> Result<()> {
        let mut buf = vec![0u8; CHUNK];
        let mut transferred: u64 = 0;
        if !progress(0, total) {
            anyhow::bail!("transfer cancelled");
        }
        loop {
            let n = src
                .read(&mut buf)
                .with_context(|| format!("read error on {}", remote.display()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .with_context(|| format!("write error on {}", local.display()))?;
            transferred += n as u64;
            if !progress(transferred, total.max(transferred)) {
                anyhow::bail!("transfer cancelled");
            }
        }
        out.flush().ok();
        Ok(())
    })();
    drop(out);
    match stream {
        Ok(()) => std::fs::rename(tmp, local)
            .inspect_err(|_| {
                let _ = std::fs::remove_file(tmp);
            })
            .with_context(|| format!("failed to finalize {}", local.display())),
        Err(e) => {
            let _ = std::fs::remove_file(tmp);
            Err(e)
        }
    }
}

/// Upload `local` to `remote` through the sibling temp `tmp`, then rename it
/// over the destination (see `SftpTransport::upload`).
fn upload_with(
    r: &Remote,
    local: &Path,
    remote: &Path,
    tmp: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    let mut in_file = std::fs::File::open(local)
        .with_context(|| format!("failed to open local {}", local.display()))?;
    let total = in_file.metadata().map(|m| m.len()).unwrap_or(0);

    let sftp = r.sftp;
    // Created outside the cleanup scope below: if the name is somehow taken,
    // that file is not ours to remove.
    let mut remote_file = sftp
        .open_mode(
            tmp,
            ssh2::OpenFlags::WRITE | ssh2::OpenFlags::EXCLUSIVE,
            0o644,
            ssh2::OpenType::File,
        )
        .with_context(|| format!("failed to create remote {}", tmp.display()))?;
    let stream = (|| -> Result<()> {
        let mut buf = vec![0u8; CHUNK];
        let mut transferred: u64 = 0;
        if !progress(0, total) {
            anyhow::bail!("transfer cancelled");
        }
        loop {
            let n = in_file
                .read(&mut buf)
                .with_context(|| format!("read error on {}", local.display()))?;
            if n == 0 {
                break;
            }
            r.note_io(remote_file.write_all(&buf[..n]))
                .with_context(|| format!("write error on {}", remote.display()))?;
            transferred += n as u64;
            if !progress(transferred, total.max(transferred)) {
                anyhow::bail!("transfer cancelled");
            }
        }
        Ok(())
    })();
    // Close the handle (flushing the last writes) before the rename. Not in
    // `Drop`, which discards the result: a close that failed or timed out
    // must not be finalized. Closed after a failed stream too: a close that
    // timed out there must stop the cleanup below.
    let close = r
        .note(remote_file.close())
        .with_context(|| format!("failed to close remote {}", tmp.display()));
    let stream = stream.and(close);
    drop(remote_file);
    match stream {
        Ok(()) => finalize_upload(r, tmp, remote)
            .with_context(|| format!("failed to finalize remote {}", remote.display())),
        // After a timeout the session takes no more calls; say where the
        // partial upload is instead.
        Err(e) if r.timed_out.get() || session_lost(&e) => {
            Err(e).with_context(|| format!("the partial upload may remain at {}", tmp.display()))
        }
        Err(e) => {
            if r.note(sftp.unlink(tmp)).is_err() {
                return Err(e).with_context(|| {
                    format!("the partial upload may remain at {}", tmp.display())
                });
            }
            Err(e)
        }
    }
}

/// The remote calls upload finalization makes, so its fallback can be tested
/// without a server.
trait FinalizeFs {
    /// Rename; with `overwrite` false the server must refuse an existing `to`.
    fn rename(&self, from: &Path, to: &Path, overwrite: bool) -> Result<()>;
    /// `Some(is_dir)` when `path` exists (a symlink is not followed).
    fn kind(&self, path: &Path) -> Option<bool>;
    fn unlink(&self, path: &Path) -> Result<()>;
    /// A call timed out: the session takes no further calls.
    fn dead(&self) -> bool;
}

impl FinalizeFs for Remote<'_> {
    fn rename(&self, from: &Path, to: &Path, overwrite: bool) -> Result<()> {
        // Only SFTP v5+ carries these flags and libssh2 speaks v3, so both are
        // a plain rename on the wire today; they state the intent. `None`
        // would mean libssh2's default, which includes OVERWRITE.
        let flags = if overwrite {
            ssh2::RenameFlags::OVERWRITE
        } else {
            ssh2::RenameFlags::empty()
        };
        Ok(self.note(self.sftp.rename(from, to, Some(flags)))?)
    }

    fn kind(&self, path: &Path) -> Option<bool> {
        self.note(self.sftp.lstat(path)).ok().map(|s| s.is_dir())
    }

    fn unlink(&self, path: &Path) -> Result<()> {
        Ok(self.note(self.sftp.unlink(path))?)
    }

    fn dead(&self) -> bool {
        self.timed_out.get()
    }
}

/// Move a finished upload from `tmp` onto `remote`. The existing file is never
/// removed before its replacement is in place: SFTP v3 servers (OpenSSH) cannot
/// rename over an existing file, so the old one is first moved aside, then
/// deleted only once the new one landed, or moved back if it did not. `tmp` is
/// removed on failure.
///
/// Once a call times out nothing more is sent (see [`SessionLost`]); the error
/// then says where the upload and the previous file may be.
fn finalize_upload(fs: &dyn FinalizeFs, tmp: &Path, remote: &Path) -> Result<()> {
    let upload_at = || format!("the upload may remain at {}", tmp.display());
    let Err(err) = fs.rename(tmp, remote, true) else {
        return Ok(());
    };
    if fs.dead() {
        return Err(err).with_context(upload_at);
    }
    // Nothing to overwrite (or a directory, which is not ours to replace): the
    // error was not about overwriting.
    let replaceable = fs.kind(remote) == Some(false);
    if fs.dead() {
        return Err(err).with_context(upload_at);
    }
    if !replaceable {
        let _ = fs.unlink(tmp);
        if fs.dead() {
            return Err(err).with_context(upload_at);
        }
        return Err(err);
    }
    let aside = temp_sibling(remote);
    if let Err(e) = fs.rename(remote, &aside, false) {
        // A failed reply does not prove the move did not happen.
        let maybe_aside = || {
            format!(
                "the previous file may now be at {}, {}",
                aside.display(),
                upload_at()
            )
        };
        if fs.dead() {
            return Err(e).with_context(maybe_aside);
        }
        let _ = fs.unlink(tmp);
        if fs.dead() {
            return Err(e).with_context(maybe_aside);
        }
        if fs.kind(&aside).is_some() && fs.rename(&aside, remote, false).is_err() {
            return Err(e)
                .with_context(|| format!("the previous file is kept as {}", aside.display()));
        }
        return Err(e);
    }
    let kept_aside = || {
        format!(
            "the previous file is kept as {}, {}",
            aside.display(),
            upload_at()
        )
    };
    match fs.rename(tmp, remote, false) {
        Ok(()) => {
            let _ = fs.unlink(&aside);
            Ok(())
        }
        Err(e) if fs.dead() => Err(e).with_context(kept_aside),
        Err(e) => {
            let _ = fs.unlink(tmp);
            if fs.dead() {
                return Err(e).with_context(kept_aside);
            }
            if let Err(restore) = fs.rename(&aside, remote, false) {
                return Err(e).with_context(|| {
                    format!(
                        "the previous file is kept as {} (moving it back failed: {restore:#})",
                        aside.display()
                    )
                });
            }
            Err(e)
        }
    }
}

/// S_IFLNK (0o120000) in the file-type bits of the mode. `readdir` returns
/// lstat-style attributes, so this identifies the link itself, not its target.
fn is_symlink(stat: &ssh2::FileStat) -> bool {
    stat.perm.map(|p| p & 0o170000 == 0o120000).unwrap_or(false)
}

/// Recursively delete a remote directory: contents first (files unlinked,
/// subdirs recursed), then the now-empty directory via `rmdir`. `readdir`
/// yields file names, so child paths are rebuilt as `dir.join(name)`.
fn remove_dir_recursive(sftp: &ssh2::Sftp, dir: &Path) -> Result<()> {
    let entries = sftp
        .readdir(dir)
        .with_context(|| format!("failed to list {}", dir.display()))?;
    for (p, stat) in entries {
        let Some(name) = p.file_name() else { continue };
        let name = name.to_string_lossy();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let child = dir.join(name.as_ref());
        // A symlink (even to a directory) is unlinked, never followed — otherwise
        // we'd recurse through the link and delete files outside this tree.
        if stat.is_dir() && !is_symlink(&stat) {
            remove_dir_recursive(sftp, &child)?;
        } else {
            sftp.unlink(&child)
                .with_context(|| format!("failed to delete {}", child.display()))?;
        }
    }
    sftp.rmdir(dir)
        .with_context(|| format!("failed to remove directory {}", dir.display()))
}

/// A hidden sibling temp path next to `path`, for atomic write-then-rename.
/// Unique per call, so concurrent transfers to one destination never share a
/// temp; callers still create it exclusively, so a clash fails instead of
/// clobbering a file that happens to have the name. The name part is cut short
/// when needed so the temp fits the usual 255-byte limit wherever the
/// destination name does.
fn temp_sibling(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    const NAME_MAX: usize = 255;
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let suffix = format!(
        ".{:x}-{:x}-{nanos:x}.sshub-part",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let room = NAME_MAX - 1 - suffix.len();
    if name.len() > room {
        let mut cut = room;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
    }
    let tmp_name = format!(".{name}{suffix}");
    match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

/// OpenSSH known_hosts key-type token for a libssh2 host-key type, if we can
/// serialize it ourselves. None → let libssh2 write the file instead.
/// Render one OpenSSH `known_hosts` entry for a host key learned on first use.
///
/// This is hand-rolled rather than delegated to libssh2's `write_file` (which
/// rewrites the whole file and drops lines it cannot parse), so the format is
/// sshub's own invention and has to be checked against OpenSSH — see
/// `entries_are_readable_by_ssh_keygen` below and docs/oracle-tests.md.
///
/// `existing` is the current file content: one that does not end in a newline
/// gets one prepended, so an entry can never be concatenated onto the previous
/// line. Port 22 is written bare, any other port in the `[host]:port` form.
fn known_hosts_entry(host: &str, port: u16, key_type: &str, key: &[u8], existing: &[u8]) -> String {
    let hostspec = if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    };
    let lead = if !existing.is_empty() && existing.last() != Some(&b'\n') {
        "\n"
    } else {
        ""
    };
    format!("{lead}{hostspec} {key_type} {}\n", b64encode(key))
}

fn keytype_name(kt: ssh2::HostKeyType) -> Option<&'static str> {
    use ssh2::HostKeyType::*;
    match kt {
        Rsa => Some("ssh-rsa"),
        Dss => Some("ssh-dss"),
        Ecdsa256 => Some("ecdsa-sha2-nistp256"),
        Ecdsa384 => Some("ecdsa-sha2-nistp384"),
        Ecdsa521 => Some("ecdsa-sha2-nistp521"),
        Ed25519 => Some("ssh-ed25519"),
        _ => None,
    }
}

/// Standard base64 (with padding) — enough to serialize a known_hosts key blob.
fn b64encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    /// The worker's message for an upload whose finalize timed out while the
    /// previous file was moved aside: the chain `upload_with` and `with_sftp`
    /// wrap around it, formatted like the worker does.
    pub(crate) fn timed_out_finalize_notice() -> String {
        let remote = Path::new("/srv/releases/2026-12/app-bundle-x86_64.tar.gz");
        let tmp = temp_sibling(remote);
        let mut fs = V3Fs::new(
            &[
                (tmp.to_str().unwrap(), "new"),
                (remote.to_str().unwrap(), "old"),
            ],
            None,
        );
        fs.lost_reply = Some((remote.to_path_buf(), true));
        let err = finalize_upload(&fs, &tmp, remote)
            .with_context(|| format!("failed to finalize remote {}", remote.display()))
            .context(SessionLost)
            .unwrap_err();
        format!("{err:#}")
    }

    /// A remote filesystem that, like an SFTP v3 server, never renames over an
    /// existing file. Any rename *from* `broken` fails, to stand in for the
    /// replacement rename failing part-way.
    struct V3Fs {
        files: std::cell::RefCell<std::collections::HashMap<PathBuf, &'static str>>,
        broken: Option<PathBuf>,
        /// A rename *from* this path is carried out but reports failure (its
        /// reply was lost); `true` = the failure is a timeout.
        lost_reply: Option<(PathBuf, bool)>,
        /// An unlink of this path times out.
        unlink_dies: Option<PathBuf>,
        dead: Cell<bool>,
        /// Calls made after a timeout, which must never happen.
        calls_when_dead: Cell<usize>,
    }

    impl V3Fs {
        fn new(files: &[(&str, &'static str)], broken: Option<&str>) -> Self {
            Self {
                files: std::cell::RefCell::new(
                    files.iter().map(|(p, c)| (PathBuf::from(p), *c)).collect(),
                ),
                broken: broken.map(PathBuf::from),
                lost_reply: None,
                unlink_dies: None,
                dead: Cell::new(false),
                calls_when_dead: Cell::new(0),
            }
        }

        fn call(&self) {
            if self.dead.get() {
                self.calls_when_dead.set(self.calls_when_dead.get() + 1);
            }
        }

        fn snapshot(&self) -> Vec<(PathBuf, &'static str)> {
            let mut v: Vec<_> = self.files.borrow().clone().into_iter().collect();
            v.sort();
            v
        }
    }

    impl FinalizeFs for V3Fs {
        fn rename(&self, from: &Path, to: &Path, _overwrite: bool) -> Result<()> {
            self.call();
            let mut files = self.files.borrow_mut();
            if self.broken.as_deref() == Some(from) || files.contains_key(to) {
                return Err(anyhow!("failure"));
            }
            let content = files.remove(from).ok_or_else(|| anyhow!("no such file"))?;
            files.insert(to.to_path_buf(), content);
            match &self.lost_reply {
                Some((p, timeout)) if p == from => {
                    self.dead.set(*timeout);
                    Err(anyhow!("no reply"))
                }
                _ => Ok(()),
            }
        }

        fn kind(&self, path: &Path) -> Option<bool> {
            self.call();
            self.files.borrow().contains_key(path).then_some(false)
        }

        fn unlink(&self, path: &Path) -> Result<()> {
            self.call();
            if self.unlink_dies.as_deref() == Some(path) {
                self.dead.set(true);
                return Err(anyhow!("timed out"));
            }
            self.files.borrow_mut().remove(path);
            Ok(())
        }

        fn dead(&self) -> bool {
            self.dead.get()
        }
    }

    #[test]
    fn upload_replaces_an_existing_file_without_an_overwrite_rename() {
        let fs = V3Fs::new(&[("/srv/.part", "new"), ("/srv/a.txt", "old")], None);
        finalize_upload(&fs, Path::new("/srv/.part"), Path::new("/srv/a.txt")).unwrap();
        assert_eq!(fs.snapshot(), vec![(PathBuf::from("/srv/a.txt"), "new")]);
    }

    /// A move-aside whose reply is lost may still have happened: the old file
    /// is moved back rather than left under the hidden name.
    #[test]
    fn a_move_aside_that_reports_failure_is_undone() {
        let mut fs = V3Fs::new(&[("/srv/.part", "new"), ("/srv/a.txt", "old")], None);
        fs.lost_reply = Some((PathBuf::from("/srv/a.txt"), false));
        assert!(finalize_upload(&fs, Path::new("/srv/.part"), Path::new("/srv/a.txt")).is_err());
        assert_eq!(fs.snapshot(), vec![(PathBuf::from("/srv/a.txt"), "old")]);
    }

    /// Regression: after a timeout the session's request state is stale, yet
    /// finalizing went on calling it; and a move-aside lost that way left the
    /// old file under a hidden name the error never mentioned.
    #[test]
    fn a_timed_out_finalize_stops_and_names_both_copies() {
        let mut fs = V3Fs::new(&[("/srv/.part", "new"), ("/srv/a.txt", "old")], None);
        fs.lost_reply = Some((PathBuf::from("/srv/a.txt"), true));
        let err =
            finalize_upload(&fs, Path::new("/srv/.part"), Path::new("/srv/a.txt")).unwrap_err();
        assert_eq!(fs.calls_when_dead.get(), 0, "called a dead session");
        let aside = fs
            .snapshot()
            .into_iter()
            .find(|(_, c)| *c == "old")
            .unwrap()
            .0;
        let msg = format!("{err:#}");
        assert!(msg.contains(&aside.display().to_string()), "{msg}");
        assert!(msg.contains("/srv/.part"), "{msg}");
    }

    /// Regression: removing the upload temp after a failed rename could time
    /// out, and finalizing went on calling the dead session (to look for or
    /// move back the previous file) without saying where the upload was.
    #[test]
    fn a_timed_out_temp_cleanup_stops_and_names_the_upload() {
        let part = Path::new("/srv/.part");
        // No file to replace; the replacement rename fails; the move-aside
        // fails (but happened).
        let no_file = V3Fs::new(&[("/srv/.part", "new")], Some("/srv/.part"));
        let rename_fails = V3Fs::new(
            &[("/srv/.part", "new"), ("/srv/a.txt", "old")],
            Some("/srv/.part"),
        );
        let mut aside_fails = V3Fs::new(&[("/srv/.part", "new"), ("/srv/a.txt", "old")], None);
        aside_fails.lost_reply = Some((PathBuf::from("/srv/a.txt"), false));
        for mut fs in [no_file, rename_fails, aside_fails] {
            fs.unlink_dies = Some(part.to_path_buf());
            let err = finalize_upload(&fs, part, Path::new("/srv/a.txt")).unwrap_err();
            assert_eq!(fs.calls_when_dead.get(), 0, "called a dead session");
            let msg = format!("{err:#}");
            assert!(msg.contains("/srv/.part"), "{msg}");
            if let Some((aside, _)) = fs.snapshot().into_iter().find(|(_, c)| *c == "old") {
                assert!(msg.contains(&aside.display().to_string()), "{msg}");
            }
        }
    }

    #[test]
    fn timeouts_mean_the_session_is_lost() {
        let timeout = ssh2::Error::new(
            ssh2::ErrorCode::Session(LIBSSH2_ERROR_TIMEOUT),
            "API timeout expired",
        );
        assert!(session_lost(
            &anyhow::Error::new(timeout).context("failed to list /srv")
        ));
        assert!(session_lost(&anyhow!(SessionLost).context("delete /srv/a")));
        let denied = ssh2::Error::new(ssh2::ErrorCode::SFTP(3), "permission denied");
        assert!(!session_lost(
            &anyhow::Error::new(denied).context("failed to list /srv")
        ));
        // Regression: a local file on a stalled network mount says the same as
        // libssh2's file handles do, and retired a healthy session.
        let local = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(!session_lost(
            &anyhow::Error::new(local).context("read error on /data/a.txt")
        ));
    }

    /// Regression: the fallback used to delete the existing file before the
    /// replacement rename, so when that rename failed both the old file and the
    /// upload were gone.
    #[test]
    fn a_failed_upload_finalize_keeps_the_existing_file() {
        let fs = V3Fs::new(
            &[("/srv/.part", "new"), ("/srv/a.txt", "old")],
            Some("/srv/.part"),
        );
        assert!(finalize_upload(&fs, Path::new("/srv/.part"), Path::new("/srv/a.txt")).is_err());
        assert_eq!(fs.snapshot(), vec![(PathBuf::from("/srv/a.txt"), "old")]);
    }

    #[test]
    fn a_failed_upload_finalize_with_no_existing_file_cleans_up() {
        let fs = V3Fs::new(&[("/srv/.part", "new")], Some("/srv/.part"));
        assert!(finalize_upload(&fs, Path::new("/srv/.part"), Path::new("/srv/a.txt")).is_err());
        assert!(fs.snapshot().is_empty());
    }

    /// Regression: the exclusive create of the temp sat inside the scope that
    /// removes the temp on failure, so a clash failed and then deleted the
    /// file that already had the name.
    #[test]
    fn a_temp_name_clash_leaves_the_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (local, tmp) = (dir.path().join("a.txt"), dir.path().join(".a.txt.part"));
        std::fs::write(&tmp, "someone else's").unwrap();
        let mut src = std::io::Cursor::new(b"payload".to_vec());
        let r = save_via_temp(
            &mut src,
            7,
            Path::new("/srv/a.txt"),
            &local,
            &tmp,
            &mut |_, _| true,
        );
        assert!(r.is_err());
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "someone else's");
        assert!(!local.exists());

        // Without a clash the same path lands the content and leaves no temp.
        std::fs::remove_file(&tmp).unwrap();
        let mut src = std::io::Cursor::new(b"payload".to_vec());
        save_via_temp(
            &mut src,
            7,
            Path::new("/srv/a.txt"),
            &local,
            &tmp,
            &mut |_, _| true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "payload");
        assert!(!tmp.exists());
    }

    /// A transport for `sshd`, keyed with its user key (no agent, no secret).
    fn sshd_transport(sshd: &crate::test_support::TempdirSshd) -> Ssh2Transport {
        let mut host = SshHost::new("dest-1");
        host.hostname = Some("127.0.0.1".into());
        host.port = Some(sshd.port);
        host.user = Some(crate::test_support::current_user());
        host.identity_file = Some(sshd.user_key.display().to_string());
        Ssh2Transport::new(host, None, AgentInfo::default())
    }

    /// Connecting and signing in run under the long limit (agent sign-in waits
    /// on the agent inside one call); transfers get the short one once SFTP is
    /// open.
    #[test]
    fn connect_runs_under_the_long_limit_and_transfers_under_the_short() {
        let Some(sshd) = crate::test_support::tempdir_sshd_with_sftp() else {
            return;
        };
        let home = tempfile::tempdir().unwrap();
        crate::config::with_test_home(home.path(), || {
            let mut t = sshd_transport(&sshd);
            t.connect().unwrap_or_else(|e| {
                panic!(
                    "{e:#}\n{}",
                    std::fs::read_to_string(&sshd.log).unwrap_or_default()
                )
            });
            assert_eq!(
                t.phase_timeouts,
                vec![
                    ("handshake", CONNECT_TIMEOUT_MS),
                    ("auth", CONNECT_TIMEOUT_MS)
                ]
            );
            assert_eq!(t.session.as_ref().unwrap().timeout(), IO_TIMEOUT_MS);
        });
    }

    /// A call that times out retires the session: later calls fail at once
    /// instead of reading the stalled request's reply. A timeout in cleanup
    /// whose error is ignored does too, and the result that landed stands.
    #[test]
    fn a_timeout_retires_the_session() {
        let Some(sshd) = crate::test_support::tempdir_sshd_with_sftp() else {
            return;
        };
        let home = tempfile::tempdir().unwrap();
        let timeout = || {
            ssh2::Error::new(
                ssh2::ErrorCode::Session(LIBSSH2_ERROR_TIMEOUT),
                "API timeout expired",
            )
        };
        crate::config::with_test_home(home.path(), || {
            let mut t = sshd_transport(&sshd);
            t.connect().unwrap();
            let failed = t.with_sftp(|_| -> Result<()> { Err(anyhow::Error::new(timeout())) });
            assert!(failed.unwrap_err().downcast_ref::<SessionLost>().is_some());
            assert!(t.session.is_none() && t.sftp.is_none());
            let later = t.list_dir(home.path()).unwrap_err();
            assert!(later.downcast_ref::<SessionLost>().is_some(), "{later:#}");

            let mut t = sshd_transport(&sshd);
            t.connect().unwrap();
            let landed = t.with_sftp(|r| {
                let _ = r.note::<()>(Err(timeout()));
                Ok(7)
            });
            assert_eq!(landed.unwrap(), 7);
            assert!(t.session.is_none());
            assert!(t.list_dir(home.path()).is_err());
        });
    }

    /// Regression: a timeout from a local file retired a healthy session; only
    /// one read or written on the server does.
    #[test]
    fn only_a_remote_file_timeout_retires_the_session() {
        let Some(sshd) = crate::test_support::tempdir_sshd_with_sftp() else {
            return;
        };
        let home = tempfile::tempdir().unwrap();
        crate::config::with_test_home(home.path(), || {
            let mut t = sshd_transport(&sshd);
            t.connect().unwrap();
            let timed_out = || std::io::Error::from(std::io::ErrorKind::TimedOut);
            let local = t.with_sftp(|_| -> Result<()> {
                Err(anyhow::Error::new(timed_out()).context("read error on /data/a.txt"))
            });
            assert!(local.is_err());
            assert!(t.session.is_some(), "a local timeout retired the session");
            t.list_dir(home.path()).unwrap();

            let remote = t.with_sftp(|r| -> Result<()> {
                r.note_io::<()>(Err(timed_out()))
                    .context("read error on /srv/a.txt")
            });
            assert!(remote.unwrap_err().downcast_ref::<SessionLost>().is_some());
            assert!(t.session.is_none());
        });
    }

    /// Regression: the exclusive create of the remote temp sat inside the scope
    /// that unlinks the temp on failure, so a clash deleted the file that
    /// already had the name.
    #[test]
    fn an_upload_temp_clash_leaves_the_existing_remote_file() {
        let Some(sshd) = crate::test_support::tempdir_sshd_with_sftp() else {
            return;
        };
        let home = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let (local, remote, tmp) = (
            files.path().join("src.txt"),
            files.path().join("a.txt"),
            files.path().join(".a.txt.part"),
        );
        std::fs::write(&local, "payload").unwrap();
        std::fs::write(&tmp, "someone else's").unwrap();
        crate::config::with_test_home(home.path(), || {
            let mut t = sshd_transport(&sshd);
            t.connect().unwrap();
            let clash = t.with_sftp(|r| upload_with(r, &local, &remote, &tmp, &mut |_, _| true));
            assert!(clash.is_err());
            assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "someone else's");
            assert!(!remote.exists());

            // Without a clash the same path lands the content and leaves no temp.
            std::fs::remove_file(&tmp).unwrap();
            t.with_sftp(|r| upload_with(r, &local, &remote, &tmp, &mut |_, _| true))
                .unwrap();
            assert_eq!(std::fs::read_to_string(&remote).unwrap(), "payload");
            assert!(!tmp.exists());
        });
    }

    /// Regression: after a failed upload stream the remote file was closed by
    /// `Drop`, which drops the result, so a close that timed out went unseen:
    /// the temp cleanup ran on the stalled session, and once the server
    /// answered again the session stayed in use.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_close_timing_out_after_a_failed_upload_retires_the_session() {
        let Some(sshd) = crate::test_support::tempdir_sshd_with_sftp() else {
            return;
        };
        // The sshd processes serving our connection: the listener's descendants.
        let listener: i32 = std::fs::read_to_string(sshd.dir.path().join("sshd.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let session_pids =
            move || {
                let parent_of = |pid: i32| -> Option<i32> {
                    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                    stat.rsplit_once(')')?
                        .1
                        .split_whitespace()
                        .nth(1)?
                        .parse()
                        .ok()
                };
                let all: Vec<i32> = std::fs::read_dir("/proc")
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect();
                let mut tree = vec![listener];
                while let Some(next) = all.iter().copied().find(|p| {
                    !tree.contains(p) && parent_of(*p).is_some_and(|pp| tree.contains(&pp))
                }) {
                    tree.push(next);
                }
                tree.remove(0);
                tree
            };
        fn signal(pids: &[i32], sig: libc::c_int) {
            for &pid in pids {
                // SAFETY: plain kill(2) on processes this test started.
                unsafe { libc::kill(pid, sig) };
            }
        }
        let home = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let (local, remote) = (files.path().join("src.txt"), files.path().join("a.txt"));
        std::fs::write(&local, "payload").unwrap();
        crate::config::with_test_home(home.path(), || {
            let mut t = sshd_transport(&sshd);
            t.connect().unwrap();
            // Close times out at 4 s, the server answers at 6 s, before a
            // cleanup call on the stalled session would time out (8 s): 2 s of
            // margin each way under load.
            t.session.as_ref().unwrap().set_timeout(4_000);
            // Cancel the upload with the server stalled, so the close of the
            // temp times out; it answers again before a cleanup call would.
            let mut stalled = None;
            let err = t
                .upload(&local, &remote, &mut |_, _| {
                    let pids = session_pids();
                    assert!(!pids.is_empty(), "no sshd session process found");
                    signal(&pids, libc::SIGSTOP);
                    stalled = Some(std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(6_000));
                        signal(&pids, libc::SIGCONT);
                    }));
                    false
                })
                .unwrap_err();
            stalled.unwrap().join().unwrap();
            assert!(err.downcast_ref::<SessionLost>().is_some(), "{err:#}");
            assert!(t.session.is_none(), "the session stayed in use");
            assert!(format!("{err:#}").contains("the partial upload may remain at"));
        });
    }

    /// Regression: every transfer to one destination used the same temp name,
    /// so two at once wrote into, and truncated, each other's temp file.
    #[test]
    fn temp_siblings_are_unique_hidden_siblings() {
        // Regression: the suffix pushed names close to the limit past 255
        // bytes, so files that transferred before failed to.
        for long in ["x".repeat(255), "ж".repeat(127)] {
            let t = temp_sibling(&Path::new("/srv").join(&long));
            let name = t.file_name().unwrap().to_str().unwrap();
            assert!(name.len() <= 255, "{} bytes", name.len());
            let head: String = long.chars().take(60).collect();
            assert!(name.starts_with(&format!(".{head}")));
        }

        let dst = Path::new("/srv/a.txt");
        let (a, b) = (temp_sibling(dst), temp_sibling(dst));
        assert_ne!(a, b);
        for t in [&a, &b] {
            assert_eq!(t.parent(), dst.parent());
            assert!(t
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".a.txt."));
        }
    }

    /// Minimal standard-base64 decode — only needed to turn a real `.pub` file
    /// back into the raw key blob `known_hosts_entry` takes. The encoder it
    /// mirrors lives in `b64encode` above.
    fn b64decode(s: &str) -> Vec<u8> {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u8);
        for c in s.bytes().filter(|c| *c != b'=') {
            let v = A.iter().position(|a| *a == c).expect("base64 alphabet") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    /// Differential test against OpenSSH: the entries sshub writes must be ones
    /// `ssh-keygen` finds by host *and* parses back to the same key. `-F` alone
    /// is not enough — it matches on the host column and happily reports a line
    /// whose key blob is garbage. `-l` is what parses the blob, and it *skips*
    /// unparseable lines silently, so the count of fingerprints is the assertion
    /// that catches a corrupt one.
    #[test]
    fn entries_are_readable_by_ssh_keygen() {
        // `-?` is an invalid flag: it prints usage and exits without touching
        // anything. Only a spawn failure means the binary is missing.
        if Command::new("ssh-keygen").arg("-?").output().is_err() {
            crate::test_support::tool_missing("ssh-keygen");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("k");
        let gen = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .output()
            .unwrap();
        assert!(gen.status.success(), "ssh-keygen -t ed25519 failed");

        let pubfile = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let blob = b64decode(pubfile.split_whitespace().nth(1).unwrap());

        // Append twice, each entry built against the file as it stands at that
        // moment — the way `verify_host_key` does it. The first lands on a
        // hand-edited file whose last line has no terminator, which is the case
        // the leading-newline logic exists for; the second lands on a file that
        // now ends cleanly and must not gain a blank line.
        let kh = dir.path().join("known_hosts");
        let mut file = String::from("# a hand-edited file with no trailing newline");
        file.push_str(&known_hosts_entry(
            "realhost",
            22,
            "ssh-ed25519",
            &blob,
            file.as_bytes(),
        ));
        file.push_str(&known_hosts_entry(
            "realhost",
            2222,
            "ssh-ed25519",
            &blob,
            file.as_bytes(),
        ));
        std::fs::write(&kh, &file).unwrap();

        assert_eq!(
            file.lines().count(),
            3,
            "an entry was concatenated onto the previous line, or added a blank one:\n{file}"
        );

        for hostspec in ["realhost", "[realhost]:2222"] {
            let found = Command::new("ssh-keygen")
                .args(["-F", hostspec, "-f"])
                .arg(&kh)
                .output()
                .unwrap();
            assert!(
                found.status.success() && !found.stdout.is_empty(),
                "ssh-keygen -F did not find {hostspec} in the entry we wrote"
            );
        }

        // Fingerprint of the source key, per OpenSSH itself.
        let want = Command::new("ssh-keygen")
            .arg("-lf")
            .arg(key.with_extension("pub"))
            .output()
            .unwrap();
        let want_fp = String::from_utf8(want.stdout).unwrap();
        let want_fp = want_fp.split_whitespace().nth(1).unwrap().to_string();

        let listed = Command::new("ssh-keygen")
            .arg("-lf")
            .arg(&kh)
            .output()
            .unwrap();
        let listed = String::from_utf8(listed.stdout).unwrap();
        let fps: Vec<&str> = listed.lines().collect();
        assert_eq!(
            fps.len(),
            2,
            "ssh-keygen -l skipped an entry it could not parse:\n{listed}"
        );
        for line in fps {
            assert_eq!(
                line.split_whitespace().nth(1),
                Some(want_fp.as_str()),
                "entry does not round-trip to the source key: {line}"
            );
        }
    }

    /// The pref list must name only algorithms OpenSSH itself knows (`ssh -Q`),
    /// cover the key types recorded for the host (also when hashed) and stay
    /// empty for unknown hosts and other ports.
    #[test]
    fn known_hostkey_prefs_follow_known_hosts() {
        if Command::new("ssh-keygen").arg("-?").output().is_err() {
            crate::test_support::tool_missing("ssh-keygen");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        // "type blob" of a freshly generated public key.
        let pubkey = |t: &str| {
            let key = home.path().join(format!("k-{t}"));
            let ok = Command::new("ssh-keygen")
                .args(["-q", "-t", t, "-N", "", "-f"])
                .arg(&key)
                .status()
                .unwrap()
                .success();
            assert!(ok, "ssh-keygen -t {t} failed");
            let p = std::fs::read_to_string(key.with_extension("pub")).unwrap();
            p.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
        };
        let (ed, rsa, ecdsa) = (pubkey("ed25519"), pubkey("rsa"), pubkey("ecdsa"));
        let plain = format!("h-ed {ed}\nh-both {rsa}\nh-both {ed}\n[h-port]:2222 {ecdsa}\n");

        let q = Command::new("ssh")
            .args(["-Q", "HostKeyAlgorithms"])
            .output()
            .unwrap();
        let known: Vec<String> = String::from_utf8_lossy(&q.stdout)
            .lines()
            .map(String::from)
            .collect();

        let kh = ssh.join("known_hosts");
        for hash in [false, true] {
            std::fs::write(&kh, &plain).unwrap();
            if hash {
                let out = Command::new("ssh-keygen")
                    .args(["-H", "-f"])
                    .arg(&kh)
                    .output()
                    .unwrap();
                assert!(out.status.success());
            }
            crate::config::with_test_home(home.path(), || {
                let prefs = |h, p| Ssh2Transport::known_hostkey_prefs(h, p);
                assert_eq!(prefs("h-ed", 22).as_deref(), Some("ssh-ed25519"));
                let both = prefs("h-both", 22).unwrap();
                assert!(
                    both.contains("ssh-ed25519") && both.contains("rsa-sha2-512"),
                    "{both}"
                );
                let port = prefs("h-port", 2222).unwrap();
                assert!(port.starts_with("ecdsa-sha2-nistp"), "{port}");
                assert_eq!(prefs("h-port", 22), None);
                assert_eq!(prefs("unknown", 22), None);
                for a in both.split(',').chain(port.split(',')) {
                    assert!(
                        known.iter().any(|k| k == a),
                        "{a} is not an OpenSSH algorithm"
                    );
                }
            });
        }
    }
}
