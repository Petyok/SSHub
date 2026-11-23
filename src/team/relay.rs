//! The join mailbox on the Hub (design 4.6 "Relay"): one waiting joiner per invite id, one admin session
//! that dials in, frames copied between them with size and time limits. The Hub can delay or drop but never
//! alter: frames are copied as `serde_json::Value`, only `"t"` and `"more"` are read.
//!
//! Two `team-serve` processes meet over `<hub_dir>/relay/<invite>.sock`:
//! the joiner's (`serve_joiner`, holds the slot with an `flock` on `<invite>.lock` and listens) and the
//! admin's (`serve_admin`, connects). Turn rule of the join protocol (see `join.rs`): after a frame the
//! other side speaks, unless the frame has `"more": true`. `"t":"done"` and `"t":"bye"` end the session.
//! A joiner's `hello` is read once and replayed to every admin that attaches; an admin that closes before
//! sending any frame was only looking (`pending_joins`) and the slot goes back to waiting.

use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use sshub_sync_proto::team::{InviteId, Role, TeamId};

use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::DeviceId;
use crate::sync::transport::{Conn, ConnError, Limits};
use crate::team::{authkeys, domain, invite, roster};

/// How long a joiner waits for an admin before the Hub ends the slot.
pub(crate) const JOIN_WAIT_SECS: u64 = 600;
/// A join session never moves more than this many frames or bytes (a roster export is a few hundred KiB).
const MAX_FRAMES: usize = 4_000;
const MAX_BYTES: usize = 32 << 20;

/// Limits for every join connection, joiner and admin side: a person types the words, so the idle time
/// is longer than the wait for the admin.
pub(crate) fn join_limits() -> Limits {
    Limits {
        // The first frame of a join is the admin's, and it comes when a person runs `team approve`,
        // up to JOIN_WAIT_SECS later. `run_ssh` kills a child that shows no hello within this time, and the
        // joiner marks no hello (it only awaits frames), so it must be as long as the wait itself.
        // A dead ssh needs no timeout: it exits by itself.
        hello: Duration::from_secs(JOIN_WAIT_SECS + 60),
        idle: Duration::from_secs(JOIN_WAIT_SECS + 60),
        round: Duration::from_secs(2 * JOIN_WAIT_SECS + 120),
    }
}

fn relay_dir(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("relay")
}

fn bye(reason: &str) -> Value {
    json!({"t": "bye", "reason": reason})
}

fn refuse(conn: &mut Conn, reason: &str) -> Result<i32> {
    let _ = conn.send(&bye(reason));
    Ok(1)
}

/// The roster of the (single) team on this Hub.
fn hub_roster(paths: &ProfilePaths) -> Result<(TeamId, LauncherStore)> {
    let team = *domain::teams(paths)?
        .first()
        .context("this Hub has no team yet")?;
    let store = domain::open(paths, &team, &team, DomainKind::Roster)?;
    Ok((team, store))
}

fn unix_conn(s: UnixStream) -> Result<Conn> {
    let r = s.try_clone()?;
    Ok(Conn::new(
        r,
        s,
        join_limits(),
        Arc::new(AtomicBool::new(false)),
    ))
}

/// Holds the slot of one invite for as long as the file is open; the kernel drops a dead holder's lock.
struct SlotLock(#[allow(dead_code)] std::fs::File);

fn try_lock(path: &std::path::Path) -> Result<Option<SlotLock>> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns; no memory is touched.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(SlotLock(f)));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(e.into())
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Clone, Copy)]
enum Side {
    Local,
    Peer,
}

fn is_end(v: &Value) -> bool {
    matches!(v.get("t").and_then(Value::as_str), Some("bye" | "done"))
}

fn is_more(v: &Value) -> bool {
    v.get("more") == Some(&Value::Bool(true))
}

/// Which end of a join this `team-serve` process is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ends {
    Joiner,
    Admin,
}

/// How a relayed session ended.
enum End {
    /// Exit code of the process: 0 after `done`, 1 otherwise.
    Finished(i32),
    /// (joiner process only) the admin's process went away before the join was done: the joiner stays
    /// and starts over with the next admin (plan 3.14: three tries).
    AdminGone,
}

/// Sent by the admin's process to the joiner's when its admin vanished (ssh closed) mid-session.
fn admin_gone() -> Value {
    json!({"t": "admin_gone"})
}

fn is_admin_gone(v: &Value) -> bool {
    v.get("t").and_then(Value::as_str) == Some("admin_gone")
}

/// Copies frames until `done`, `bye`, an error, or a limit.
fn relay_loop(local: &mut Conn, peer: &mut Conn, mut turn: Side, role: Ends) -> Result<End> {
    let (mut frames, mut bytes) = (0usize, 0usize);
    loop {
        let (from, to): (&mut Conn, &mut Conn) = match turn {
            Side::Local => (&mut *local, &mut *peer),
            Side::Peer => (&mut *peer, &mut *local),
        };
        let from_peer = matches!(turn, Side::Peer);
        let v = match from.recv() {
            Ok(v) if from_peer && role == Ends::Joiner && is_admin_gone(&v) => {
                return Ok(End::AdminGone)
            }
            Ok(v) => v,
            Err(e) => {
                if role == Ends::Admin && !from_peer {
                    // This admin's ssh ended: the joiner is not told it failed, only that its admin left.
                    let _ = to.send(&admin_gone());
                    return Ok(End::Finished(1));
                }
                if role == Ends::Joiner && from_peer {
                    return Ok(End::AdminGone);
                }
                let why = match e {
                    ConnError::Timeout => "the other side did not answer in time",
                    _ => "the other side went away",
                };
                let _ = to.send(&bye(why));
                return Ok(End::Finished(1));
            }
        };
        frames += 1;
        bytes += v.to_string().len();
        if frames > MAX_FRAMES || bytes > MAX_BYTES {
            let _ = to.send(&bye("the join session is too large"));
            let _ = from.send(&bye("the join session is too large"));
            return Ok(End::Finished(1));
        }
        if to.send(&v).is_err() {
            let _ = from.send(&bye("the other side went away"));
            return Ok(End::Finished(1));
        }
        if is_end(&v) {
            return Ok(End::Finished(i32::from(
                v.get("t").and_then(Value::as_str) != Some("done"),
            )));
        }
        if !is_more(&v) {
            turn = match turn {
                Side::Local => Side::Peer,
                Side::Peer => Side::Local,
            };
        }
    }
}

/// Forwards the first frame `first` (from `peer` to `local`), then relays the rest.
fn carry(local: &mut Conn, peer: &mut Conn, first: Value, role: Ends) -> Result<End> {
    local.send(&first).map_err(|e| anyhow::anyhow!("{e}"))?;
    if is_end(&first) {
        return Ok(End::Finished(0));
    }
    let turn = if is_more(&first) {
        Side::Peer
    } else {
        Side::Local
    };
    relay_loop(local, peer, turn, role)
}

/// `team-serve --invite <id>` with `join <id>`: the joiner's end. One slot per invite.
pub(crate) fn serve_joiner(
    paths: &ProfilePaths,
    invite_id: &InviteId,
    conn: &mut Conn,
) -> Result<i32> {
    let (_, roster_db) = hub_roster(paths)?;
    match roster::invite(&roster_db, invite_id)? {
        Some(row) if invite::live(&row, crate::store::now_ts()) => {}
        _ => return refuse(conn, "this invite is not valid any more"),
    }
    let dir = relay_dir(paths);
    std::fs::create_dir_all(&dir)?;
    crate::secure_fs::restrict_dir(&dir);
    let Some(_slot) = try_lock(&dir.join(format!("{}.lock", invite_id.hex())))? else {
        return refuse(conn, "slot taken");
    };
    let sock = dir.join(format!("{}.sock", invite_id.hex()));
    let bind = || -> Result<UnixListener> {
        let _ = std::fs::remove_file(&sock); // a dead holder's leftover; the lock proves nobody else listens
        let l = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
        crate::secure_fs::restrict_file(&sock);
        l.set_nonblocking(true)?;
        Ok(l)
    };
    let mut listener = bind()?;
    let _cleanup = RemoveOnDrop(sock.clone());
    let mut hello = conn.recv_hello().map_err(|e| anyhow::anyhow!("{e}"))?;
    if hello.get("t").and_then(Value::as_str) != Some("hello") {
        return refuse(conn, "expected a hello");
    }
    let mut deadline = Instant::now() + Duration::from_secs(JOIN_WAIT_SECS);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                let mut admin = unix_conn(stream)?;
                if admin.send(&hello).is_err() {
                    continue;
                }
                // Closed before any frame: the admin only looked. Back to waiting.
                let Ok(first) = admin.recv() else { continue };
                drop(listener);
                let _ = std::fs::remove_file(&sock); // later admin dials find no slot: ignored
                match carry(conn, &mut admin, first, Ends::Joiner)? {
                    End::Finished(code) => return Ok(code),
                    End::AdminGone => {
                        // The admin's process ended before the join was done (the words typed were
                        // wrong, or it died): the joiner stays, starts over with a fresh hello, and the
                        // slot opens for the next admin. The joiner counts these as its tries.
                        if conn.send(&json!({"t": "retry"})).is_err() {
                            return Ok(1);
                        }
                        hello = match conn.recv() {
                            Ok(h) if h.get("t").and_then(Value::as_str) == Some("hello") => h,
                            _ => return Ok(1),
                        };
                        listener = bind()?;
                        deadline = Instant::now() + Duration::from_secs(JOIN_WAIT_SECS);
                        continue;
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                // The joiner hung up while waiting for an admin: nobody is left to approve, free the
                // slot now (its lock and socket go with this return), not when the wait runs out.
                if conn.peer_closed() {
                    return Ok(1);
                }
                if Instant::now() > deadline {
                    return refuse(conn, "no admin came in time");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// `team-serve --device <id>` with `join <invite>`: an admin's end. Only an active admin or owner that the
/// invite's approver allows; one active session per invite (a second dial finds no slot).
pub(crate) fn serve_admin(
    paths: &ProfilePaths,
    device: &DeviceId,
    invite_id: &InviteId,
    conn: &mut Conn,
) -> Result<i32> {
    let (_, roster_db) = hub_roster(paths)?;
    if !matches!(
        roster::role_of(&roster_db, device)?,
        Some(Role::Admin | Role::Owner)
    ) {
        return refuse(conn, "only admins can approve a join");
    }
    match roster::invite(&roster_db, invite_id)? {
        Some(row)
            if invite::live(&row, crate::store::now_ts())
                && invite::approvable_by(&row, device) => {}
        _ => return refuse(conn, "this invite is not open for you"),
    }
    let sock = relay_dir(paths).join(format!("{}.sock", invite_id.hex()));
    let Ok(stream) = UnixStream::connect(&sock) else {
        return refuse(conn, "nobody is waiting on this invite");
    };
    let mut joiner = unix_conn(stream)?;
    let Ok(hello) = joiner.recv_hello() else {
        return refuse(conn, "another admin is handling this invite");
    };
    match carry(conn, &mut joiner, hello, Ends::Admin)? {
        End::Finished(code) => Ok(code),
        End::AdminGone => Ok(1),
    }
}
