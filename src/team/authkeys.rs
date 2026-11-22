//! The one renderer of the Hub's `authorized_keys` file (plan 3.7, 3.10, design 6).
//!
//! sshd never opens SQLite: `AuthorizedKeysCommand` prints `<hub_dir>/authorized_keys.rendered`.
//! Every writer goes through [`render`]: exclusive `flock`, the roster read inside ONE read
//! transaction, a temp file in the same directory, `rename(2)`, and a generation (the roster op
//! count) that never goes down, so a process that started before a removal cannot put an older
//! roster back. `main_serve` renders on every start, so a crash between a DB commit and the file
//! leaves nothing stale.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use sshub_sync_proto::team::InviteId;

use crate::profile::ProfilePaths;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::DeviceId;
use crate::team::{domain, goodbye, roster};

/// A cut device keeps its goodbye line this long (design 6).
pub(crate) const GOODBYE_WINDOW_SECS: i64 = 90 * 86_400;

/// `<profile root>/team-hub`: everything the Hub owns outside the team databases.
pub(crate) fn hub_dir(paths: &ProfilePaths) -> PathBuf {
    paths.root.join("team-hub")
}

fn rendered_path(paths: &ProfilePaths) -> PathBuf {
    hub_dir(paths).join("authorized_keys.rendered")
}

fn gen_path(paths: &ProfilePaths) -> PathBuf {
    hub_dir(paths).join("authorized_keys.rendered.gen")
}

/// The door of an empty Hub: the ssh key of the claim string (plan 3.10, claim template).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimDoor {
    Normal([u8; 32]),
    Restore([u8; 32]),
}

/// One template per kind of line; each has exactly one regex in plan 3.10.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Template<'a> {
    Member(&'a str),
    Invite(&'a str),
    Goodbye(&'a str),
    Claim { restore: bool },
}

/// SSH wire format of an Ed25519 key (`string "ssh-ed25519"`, `string key`): 51 bytes, which is
/// 68 base64 characters with no padding.
pub(crate) fn ssh_wire_blob_b64(ed25519_pub: &[u8; 32]) -> String {
    let mut blob = Vec::with_capacity(51);
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&32u32.to_be_bytes());
    blob.extend_from_slice(ed25519_pub);
    B64.encode(blob)
}

pub(crate) fn authkey_line(template: Template<'_>, key: &[u8; 32]) -> String {
    let command = match template {
        Template::Member(d) => format!("sshub team-serve --device {d}"),
        Template::Invite(i) => format!("sshub team-serve --invite {i}"),
        Template::Goodbye(d) => format!("sshub team-goodbye --device {d}"),
        Template::Claim { restore: false } => "sshub team-claim-serve".to_string(),
        Template::Claim { restore: true } => "sshub team-claim-serve --restore".to_string(),
    };
    format!(
        "restrict,command=\"{command}\" ssh-ed25519 {}",
        ssh_wire_blob_b64(key)
    )
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The four regexes of plan 3.10 by hand (the crate has no regex dependency). `Some(index)` of the
/// template a line matches: 0 member, 1 invite, 2 goodbye, 3 claim.
#[cfg(test)]
pub(crate) fn line_template(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("restrict,command=\"")?;
    let (command, tail) = rest.split_once("\" ssh-ed25519 ")?;
    if tail.len() != 68
        || !tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return None;
    }
    if let Some(id) = command.strip_prefix("sshub team-serve --device ") {
        return is_hex16(id).then_some(0);
    }
    if let Some(id) = command.strip_prefix("sshub team-serve --invite ") {
        return is_hex16(id).then_some(1);
    }
    if let Some(id) = command.strip_prefix("sshub team-goodbye --device ") {
        return is_hex16(id).then_some(2);
    }
    matches!(
        command,
        "sshub team-claim-serve" | "sshub team-claim-serve --restore"
    )
    .then_some(3)
}

/// Pure: the lines of the file, sorted and de-duplicated. An id that is not 16 lowercase hex is
/// skipped (it could not be put inside the quoted command), never repaired.
pub(crate) fn render_lines(
    devices: &[(DeviceId, [u8; 32])],
    invites: &[(InviteId, [u8; 32])],
    goodbyes: &[(DeviceId, [u8; 32])],
    claim: Option<ClaimDoor>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (d, k) in devices.iter().filter(|(d, _)| is_hex16(d)) {
        lines.push(authkey_line(Template::Member(d), k));
    }
    for (i, k) in invites {
        lines.push(authkey_line(Template::Invite(&i.hex()), k));
    }
    for (d, k) in goodbyes.iter().filter(|(d, _)| is_hex16(d)) {
        lines.push(authkey_line(Template::Goodbye(d), k));
    }
    match claim {
        Some(ClaimDoor::Normal(k)) => {
            lines.push(authkey_line(Template::Claim { restore: false }, &k))
        }
        Some(ClaimDoor::Restore(k)) => {
            lines.push(authkey_line(Template::Claim { restore: true }, &k))
        }
        None => {}
    }
    lines.sort();
    lines.dedup();
    lines
}

/// The claim door: present only while `claim.hash` exists (plan 3.14 item 7.1); `claim.restore`
/// selects the restore template; `claim.pub` holds the claim ssh key (32 raw bytes, or 64 hex).
fn claim_door(paths: &ProfilePaths) -> Result<Option<ClaimDoor>> {
    let dir = hub_dir(paths);
    if !dir.join("claim.hash").exists() {
        return Ok(None);
    }
    let raw = fs::read(dir.join("claim.pub")).context("read claim.pub")?;
    let key: [u8; 32] = if raw.len() == 32 {
        raw.try_into().expect("length checked")
    } else {
        let text = String::from_utf8_lossy(&raw);
        hex::decode(text.trim())
            .ok()
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
            .context("claim.pub is not a 32 byte key")?
    };
    Ok(Some(if dir.join("claim.restore").exists() {
        ClaimDoor::Restore(key)
    } else {
        ClaimDoor::Normal(key)
    }))
}

struct Lock(File);

impl Lock {
    fn take(dir: &Path) -> Result<Self> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join("authorized_keys.lock"))
            .context("open authorized_keys.lock")?;
        // SAFETY: flock on a descriptor this process owns.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error()).context("lock authorized_keys.lock");
        }
        Ok(Self(f))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: releasing the lock taken in `take`.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn read_gen(paths: &ProfilePaths) -> Option<u64> {
    fs::read_to_string(gen_path(paths))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Temp file in the same directory, fsync, `rename(2)`.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().context("no parent directory")?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        std::process::id()
    ));
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path).with_context(|| format!("rename onto {}", path.display()))?;
    Ok(())
}

/// What the roster says, read in one snapshot.
struct Snapshot {
    generation: u64,
    devices: Vec<(DeviceId, [u8; 32])>,
    invites: Vec<(InviteId, [u8; 32])>,
    goodbyes: Vec<(DeviceId, [u8; 32])>,
}

/// Reads inside one deferred (read) transaction: no writer is ever blocked and the renderer can
/// never write. An accessor that tried to open its own transaction would fail loudly here.
fn snapshot(
    store: &crate::store::LauncherStore,
    paths: &ProfilePaths,
    now: i64,
) -> Result<Snapshot> {
    store.with_conn(|c| Ok(c.execute_batch("BEGIN DEFERRED")?))?;
    let read = (|| -> Result<Snapshot> {
        let generation: i64 = store
            .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_ops", [], |r| r.get(0))?))?;
        let mut devices = roster::live_devices(store)?;
        devices.extend(goodbye::vetoable_devices(store, now)?);
        let invites = roster::open_invites(store, now)?
            .into_iter()
            .map(|i| (i.invite, i.ssh_pub))
            .collect();
        let cuts = goodbye::goodbye_rows(store, now)?;
        let goodbyes = cuts.iter().map(|c| (c.device.clone(), c.ed25519)).collect();
        goodbye::render_set(paths, &cuts)?;
        Ok(Snapshot {
            generation: generation as u64,
            devices,
            invites,
            goodbyes,
        })
    })();
    let end = store.with_conn(|c| Ok(c.execute_batch("ROLLBACK")?));
    let snap = read?;
    end?;
    Ok(snap)
}

/// Writes the one rendered file atomically and returns its generation.
pub fn render(paths: &ProfilePaths) -> Result<u64> {
    render_at(paths, crate::store::now_ts())
}

/// The render that follows a roster commit (`serve_domain`). Under the e2e hook `SSHUB_E2E_RENDER_DELAY_MS`
/// it is slow, to prove that a removal committed meanwhile is not overwritten and that the file is never
/// seen half written. Only THIS render is slow: the render every process does at its start must not be, or
/// every round of the next minutes would miss the client's 4.5 s hello limit.
pub(crate) fn render_after_commit(paths: &ProfilePaths) -> Result<u64> {
    #[cfg(feature = "e2e-hooks")]
    if let Some(ms) = std::env::var("SSHUB_E2E_RENDER_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    render(paths)
}

pub(crate) fn render_at(paths: &ProfilePaths, now: i64) -> Result<u64> {
    let dir = hub_dir(paths);
    fs::create_dir_all(&dir).context("create the Hub directory")?;
    crate::secure_fs::restrict_dir(&dir);
    let _lock = Lock::take(&dir)?;

    let teams = domain::teams(paths)?;
    if teams.len() > 1 {
        bail!("this Hub holds more than one team");
    }
    let snap = match teams.first() {
        Some(team) => {
            let store = domain::open(paths, team, team, DomainKind::Roster)?;
            snapshot(&store, paths, now)?
        }
        None => {
            goodbye::render_set(paths, &[])?;
            Snapshot {
                generation: 0,
                devices: vec![],
                invites: vec![],
                goodbyes: vec![],
            }
        }
    };

    // Never replace a file with a lower generation (a restored older database resets it first).
    if let Some(old) = read_gen(paths) {
        if old > snap.generation && rendered_path(paths).exists() {
            return Ok(old);
        }
    }
    let lines = render_lines(
        &snap.devices,
        &snap.invites,
        &snap.goodbyes,
        claim_door(paths)?,
    );
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    write_atomic(&rendered_path(paths), text.as_bytes(), 0o600)?;
    write_atomic(
        &gen_path(paths),
        snap.generation.to_string().as_bytes(),
        0o600,
    )?;
    Ok(snap.generation)
}

/// Restore door: forget the generation so an older restored database can render.
pub(crate) fn reset_generation(paths: &ProfilePaths) -> Result<()> {
    match fs::remove_file(gen_path(paths)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("remove the generation file"),
    }
}

/// Called by `bootstrap::claim_serve` once the genesis (or the verified restore chain) is stored:
/// the door is deleted and the claim line leaves the rendered file.
pub(crate) fn close_claim_door(paths: &ProfilePaths) -> Result<()> {
    let dir = hub_dir(paths);
    for name in ["claim.hash", "claim.restore"] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {name}")),
        }
    }
    render(paths)?;
    Ok(())
}

/// For the CLI `main_hub_admin init`: does the roster hold a genesis?
pub(crate) fn genesis_stored(paths: &ProfilePaths) -> Result<bool> {
    let teams = domain::teams(paths)?;
    let Some(team) = teams.first() else {
        return Ok(false);
    };
    let store = domain::open(paths, team, team, DomainKind::Roster)?;
    let n: i64 =
        store.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_ops", [], |r| r.get(0))?))?;
    Ok(n > 0)
}
