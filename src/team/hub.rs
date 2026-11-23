//! The Team Hub's process entry points (plan 3.7): `team-serve`, `team-goodbye`,
//! `team-claim-serve`, `team-hub init|backup|restore`.
//!
//! The Hub never decides membership: it reads the roster state the authority function derived
//! (`roster::live_devices`) and relays. One grammar parser reads `SSH_ORIGINAL_COMMAND`.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sshub_sync_proto::team::{DomainId, HubRef, InviteId, TeamId};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::canonical::b64_encode;
use crate::sync::protocol::{run_sync_serve_in, RoundDomain, SyncLink};
use crate::sync::transport::{Conn, Limits};
use crate::team::{authkeys, bootstrap, domain, quota, relay, roster, seen};

// ---- grammar ---------------------------------------------------------------------------------

/// What a key line allows: a member's key may open a domain or the admin side of a join, an
/// invite key only its own `join`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Allow {
    Device,
    Invite(InviteId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmd {
    Sync(DomainId),
    Join(InviteId),
    /// `roster <team>`: the signed roster chain, read-only (recovery on a machine with no roster).
    Roster(DomainId),
}

/// `^sync [0-9a-f]{16}$` or `^join [0-9a-f]{16}$`, nothing else (plan 3.10). No trimming: a
/// trailing space or newline is an extra token.
pub(crate) fn parse_original_command(s: &str, allow: Allow) -> Result<Cmd> {
    let (verb, id) = s.split_once(' ').context("not a team command")?;
    let id = DomainId::parse(id).map_err(|e| anyhow::anyhow!(e))?;
    match (verb, allow) {
        ("sync", Allow::Device) => Ok(Cmd::Sync(id)),
        ("join", Allow::Device) => Ok(Cmd::Join(id)),
        ("roster", Allow::Device) => Ok(Cmd::Roster(id)),
        ("join", Allow::Invite(inv)) if inv == id => Ok(Cmd::Join(id)),
        _ => bail!("not allowed for this key"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Device(String),
    Invite(InviteId),
}

/// `team-serve --device <hex16>` or `team-serve --invite <hex16>`, exactly one.
pub(crate) fn parse_serve_args(args: &[String]) -> Result<Mode> {
    let [flag, id] = args else {
        bail!("usage: team-serve --device <id> | --invite <id>");
    };
    let id = DomainId::parse(id).map_err(|e| anyhow::anyhow!(e))?;
    match flag.as_str() {
        "--device" => Ok(Mode::Device(id.hex())),
        "--invite" => Ok(Mode::Invite(id)),
        _ => bail!("usage: team-serve --device <id> | --invite <id>"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Sync(DomainId),
    /// An admin dials the relay for this invite.
    Admin(InviteId),
    /// A joiner waits in the relay slot of this invite.
    Joiner(InviteId),
    /// A member's key asks for the roster chain.
    Roster(DomainId),
}

/// The one routing decision of `main_serve`: key line plus the client's command.
pub(crate) fn route(mode: &Mode, original: &str) -> Result<Route> {
    match mode {
        Mode::Device(_) => Ok(match parse_original_command(original, Allow::Device)? {
            Cmd::Sync(d) => Route::Sync(d),
            Cmd::Join(i) => Route::Admin(i),
            Cmd::Roster(t) => Route::Roster(t),
        }),
        Mode::Invite(inv) => match parse_original_command(original, Allow::Invite(*inv))? {
            Cmd::Join(i) => Ok(Route::Joiner(i)),
            Cmd::Sync(_) | Cmd::Roster(_) => bail!("not allowed for this key"),
        },
    }
}

// ---- the round guard -------------------------------------------------------------------------

fn bye(reason: &str) -> Value {
    json!({"t": "bye", "reason": reason})
}

/// Wraps the link of a `--device` line: the first frame must be a Hello from exactly that device
/// for exactly the domain asked for in `SSH_ORIGINAL_COMMAND`, else the round ends with a Bye
/// before the protocol reads it. Also remembers the format the client speaks.
pub(crate) struct LineGuard<'a, L: SyncLink> {
    inner: &'a mut L,
    device: String,
    domain: DomainId,
    checked: bool,
    pub(crate) team_format: Option<u16>,
    /// A device in the recovery-veto door: of all the ops it sends only its own `RecoveryReject` is taken.
    pub(crate) only_recovery_reject: bool,
    /// A device admitted to a space only by the Q8 rule (listed owner/admin device of a space admin, not yet
    /// in the space log): of all the ops it sends only its own self-naming `ShareMemberAdd` is taken.
    pub(crate) only_self_add: bool,
}

impl<'a, L: SyncLink> LineGuard<'a, L> {
    pub(crate) fn new(inner: &'a mut L, device: &str, domain: DomainId) -> Self {
        Self {
            inner,
            device: device.to_string(),
            domain,
            checked: false,
            team_format: None,
            only_recovery_reject: false,
            only_self_add: false,
        }
    }

    /// Everything the client pushes in a `tail` frame must be its own `RecoveryReject`.
    fn tail_allowed(&self, v: &Value) -> bool {
        use crate::sync::oplog::{Op, OpBody};
        use crate::sync::protocol::SyncMsg;
        use sshub_sync_proto::team::TeamOp;
        if v.get("t").and_then(Value::as_str) != Some("tail") {
            return true;
        }
        let Ok(SyncMsg::Tail { ops, .. }) = serde_json::from_value::<SyncMsg>(v.clone()) else {
            return false;
        };
        ops.iter().all(|w| {
            Op::from_canonical(&w.canonical, w.sig).is_ok_and(|op| {
                op.device_id == self.device
                    && match &op.body {
                        OpBody::Team(TeamOp::RecoveryReject { .. }) => self.only_recovery_reject,
                        OpBody::Team(TeamOp::ShareMemberAdd { members, .. }) => {
                            self.only_self_add
                                && members.len() == 1
                                && members[0].device.device_id() == self.device
                        }
                        _ => false,
                    }
            })
        })
    }

    fn veto_filter(&mut self, v: &Value) -> Result<()> {
        if (self.only_recovery_reject || self.only_self_add) && !self.tail_allowed(v) {
            let why = if self.only_self_add {
                "only its own addition to the space is taken from a device that is not in the space yet"
            } else {
                "only a RecoveryReject is taken from a device its recovery cut"
            };
            let _ = self.inner.send(&bye(why));
            bail!("round ended: {why}");
        }
        Ok(())
    }

    fn check(&mut self, v: &Value) -> Result<()> {
        self.checked = true;
        let why = if v["t"] != "hello" {
            Some("expected hello")
        } else if v["device_id"].as_str() != Some(self.device.as_str()) {
            Some("device differs from the key")
        } else if v["domain"].as_str() != Some(self.domain.hex().as_str()) {
            Some("domain missing or not allowed")
        } else {
            None
        };
        if let Some(why) = why {
            let _ = self.inner.send(&bye(why));
            bail!("round ended: {why}");
        }
        self.team_format = v["team_format"]
            .as_u64()
            .and_then(|f| u16::try_from(f).ok());
        Ok(())
    }
}

impl<L: SyncLink> SyncLink for LineGuard<'_, L> {
    fn send(&mut self, v: &Value) -> Result<()> {
        self.inner.send(v)
    }

    fn recv(&mut self) -> Result<Value> {
        let v = self.inner.recv()?;
        if !self.checked {
            self.check(&v)?;
        }
        self.veto_filter(&v)?;
        Ok(v)
    }

    fn recv_first(&mut self) -> Result<Value> {
        let v = self.inner.recv_first()?;
        self.check(&v)?;
        Ok(v)
    }
}

// ---- admission and one served round ----------------------------------------------------------

pub(crate) fn domain_db_path(paths: &ProfilePaths, team: &TeamId, dom: &DomainId) -> PathBuf {
    let dir = domain::team_dir(paths, team);
    if dom == team {
        dir.join("roster.db")
    } else {
        dir.join(format!("share-{}.db", dom.hex()))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    Ok {
        team: TeamId,
        kind: DomainKind,
    },
    /// A device cut ONLY by a recovery device, on the roster domain: the one door that lets it in, to push
    /// its `RecoveryReject` (design 4.3 3b). Nothing else is taken from it.
    Veto {
        team: TeamId,
    },
    /// A SPACE round for a device the roster lists as an active owner/admin that is not in the space log yet,
    /// while its member is an active admin of the space (Q8): it may read the space and push its own
    /// self-naming `ShareMemberAdd`, and nothing else.
    SelfAdd {
        team: TeamId,
    },
    Refused(&'static str),
}

/// The Hub's refusal of a device that is not an active member of a space's log.
pub(crate) const NOT_SPACE_MEMBER: &str = "not a member of this space";

fn is_live(store: &crate::store::LauncherStore, device: &str) -> Result<bool> {
    Ok(roster::live_devices(store)?
        .iter()
        .any(|(d, _)| d == device))
}

/// A space the Hub just created has an empty log: its creator (`sync_meta share_creator`, written by
/// `open_share` from the roster's `ShareCreate`) may open it to push the genesis. Once the log holds
/// an op, membership is read from the log alone.
fn is_creator_of_empty(share: &crate::store::LauncherStore, device: &str) -> Result<bool> {
    if op_count(share)? != 0 {
        return Ok(false);
    }
    share.with_conn(|c| {
        let creator: Option<Vec<u8>> = c
            .query_row(
                "SELECT value FROM sync_meta WHERE key = 'share_creator'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(creator.is_some_and(|v| v == device.as_bytes()))
    })
}

/// The same for an empty log of a space the Hub got back through a restore: an active admin or owner of
/// the roster may open it, to push what the space held (the ops verify themselves; a genesis not signed
/// by the space's creator stays void).
fn is_admin_of_empty(
    share: &crate::store::LauncherStore,
    roster_db: &crate::store::LauncherStore,
    device: &str,
) -> Result<bool> {
    if op_count(share)? != 0 {
        return Ok(false);
    }
    Ok(matches!(
        roster::role_of(roster_db, &device.to_string())?,
        Some(sshub_sync_proto::team::Role::Admin | sshub_sync_proto::team::Role::Owner)
    ))
}

fn register_roster_device(
    share: &crate::store::LauncherStore,
    roster_db: &crate::store::LauncherStore,
    device: &str,
) -> Result<()> {
    use crate::sync::oplog::{Attendance, DeviceKind, DeviceRole, VerifiedBy};
    let row = roster_db
        .sync_devices()?
        .into_iter()
        .find(|d| d.id == device)
        .context("the roster has no key for this device")?;
    share.sync_register_device(
        &row.public,
        &row.name,
        DeviceRole::Holder,
        Attendance::Attended,
        DeviceKind::Terminal,
        VerifiedBy::Sas,
    )?;
    Ok(())
}

/// Device D may open domain S only if D is an active member (or the relay) of the roster for the
/// roster domain, or of the share log's members for a share domain. A refusal creates no file.
pub(crate) fn admit(paths: &ProfilePaths, device: &str, dom: &DomainId) -> Result<Admit> {
    let teams = domain::teams(paths)?;
    ensure!(teams.len() <= 1, "this Hub holds more than one team");
    let Some(team) = teams.first().copied() else {
        return Ok(Admit::Refused("this Hub has no team yet"));
    };
    let roster_db = domain::open(paths, &team, &team, DomainKind::Roster)?;
    if *dom == team {
        return Ok(if is_live(&roster_db, device)? {
            Admit::Ok {
                team,
                kind: DomainKind::Roster,
            }
        } else if crate::team::recovery::cut_only_by_recovery(&roster_db, &device.to_string())? {
            Admit::Veto { team }
        } else {
            Admit::Refused("not a member of this team")
        });
    }
    let listed = |paths: &ProfilePaths| -> Result<bool> {
        Ok(domain::list(paths, &team)?
            .iter()
            .any(|(d, k)| d == dom && *k == DomainKind::Share))
    };
    if !listed(paths)? {
        // A space created in the roster a moment ago has no database yet.
        ensure_share_dbs(paths)?;
        if !listed(paths)? {
            return Ok(Admit::Refused("no such space"));
        }
    }
    // `open_share` (not a raw open) so the space database holds the CURRENT `share_roster_devices` before
    // anything is decided: the roster writer runs after a roster settle, and a roster round and a space
    // round of one device are separate Hub processes.
    let share = domain::open_share(paths, &team, dom, &roster_db)?;
    Ok(
        if is_live(&share, device)?
            || is_creator_of_empty(&share, device)?
            || is_admin_of_empty(&share, &roster_db, device)?
        {
            Admit::Ok {
                team,
                kind: DomainKind::Share,
            }
        } else if roster::share_self_add_eligible(&roster_db, &share, &device.to_string())? {
            Admit::SelfAdd { team }
        } else {
            Admit::Refused(NOT_SPACE_MEMBER)
        },
    )
}

fn op_count(store: &crate::store::LauncherStore) -> Result<i64> {
    store.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM sync_ops", [], |r| r.get(0))?))
}

fn record_format(roster: &crate::store::LauncherStore, device: &str, format: u16) -> Result<()> {
    roster.with_conn(|c| {
        c.execute(
            "INSERT OR REPLACE INTO team_device_format (device_id, team_format, at) VALUES (?1, ?2, ?3)",
            rusqlite::params![device, format, crate::store::now_ts()],
        )?;
        Ok(())
    })
}

/// e2e only: one line per commit/render event of a Hub process in `<hub dir>/e2e-events.log` (a forced
/// command's stderr goes to the client, so a Hub-side crash or a skipped render would otherwise leave no
/// trace). Without the feature this does nothing.
pub(crate) fn e2e_event(paths: &ProfilePaths, what: &str) {
    #[cfg(feature = "e2e-hooks")]
    {
        use std::io::Write as _;
        let line = format!(
            "{} pid={} {what}\n",
            crate::store::now_ts(),
            std::process::id()
        );
        let _ = fs::create_dir_all(authkeys::hub_dir(paths));
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(authkeys::hub_dir(paths).join("e2e-events.log"))
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
    #[cfg(not(feature = "e2e-hooks"))]
    let _ = (paths, what);
}

/// One round for a `--device` line. `Ok(true)` = served, `Ok(false)` = refused with a Bye (exit 1).
pub(crate) fn serve_domain<L: SyncLink>(
    paths: &ProfilePaths,
    hub_id: &DeviceIdentity,
    device: &str,
    dom: &DomainId,
    link: &mut L,
) -> Result<bool> {
    let (team, kind, veto, self_add) = match admit(paths, device, dom)? {
        Admit::Ok { team, kind } => (team, kind, false, false),
        Admit::Veto { team } => (team, DomainKind::Roster, true, false),
        Admit::SelfAdd { team } => (team, DomainKind::Share, false, true),
        Admit::Refused(why) => {
            quota::log_reject(dom, device, why);
            link.send(&bye(why))?;
            return Ok(false);
        }
    };
    let db_path = domain_db_path(paths, &team, dom);
    if let Err(why) = quota::check_domain_db(&db_path) {
        link.send(&bye(&why))?;
        return Ok(false);
    }
    let store = domain::open(paths, &team, dom, kind)?;
    if self_add {
        // The handshake authenticates the peer from the space log's own device table, which does not hold a
        // device that is not in the space yet: put its roster key there for this round (the settle of its
        // own self-add then owns the row).
        register_roster_device(
            &store,
            &domain::open(paths, &team, &team, DomainKind::Roster)?,
            device,
        )?;
    }
    let roster_db = match kind {
        DomainKind::Roster => None,
        DomainKind::Share => Some(domain::open(paths, &team, &team, DomainKind::Roster)?),
        DomainKind::Personal => bail!("a personal domain is not served by the team Hub"),
    };
    let roster_ref = roster_db.as_ref().unwrap_or(&store);
    let min_format = roster::policy(roster_ref)?.min_format;
    let before = if kind == DomainKind::Roster {
        op_count(&store)?
    } else {
        0
    };

    let sink = seen::hub_sink(&store, *dom);
    let round_dom = RoundDomain {
        id: *dom,
        kind,
        team_format: crate::team::team_format(),
        min_format,
        seen: Some(&sink),
        // the cut device's row is `revoked`; the handshake lets exactly this device through, for this round
        accept_revoked_peer: veto.then(|| device.to_string()),
    };
    let mut guard = LineGuard::new(link, device, *dom);
    if veto {
        guard.only_recovery_reject = true;
    }
    guard.only_self_add = self_add;
    // The protocol function of the team path; never `run_sync_serve_notify` (it mails on Red ops).
    e2e_event(
        paths,
        &format!("round start device={device} domain={}", dom.hex()),
    );
    let round = run_sync_serve_in(&store, hub_id, &mut guard, &round_dom);
    e2e_event(
        paths,
        &format!(
            "round end device={device} domain={} ok={} ops {before} -> {}",
            dom.hex(),
            round.is_ok(),
            op_count(&store).unwrap_or(-1)
        ),
    );
    if let Some(f) = guard.team_format {
        if let Err(e) = record_format(roster_ref, device, f) {
            eprintln!("sshub team-hub: format not recorded: {e:#}");
        }
    }
    // Over the cap after the round: logged; the next round is refused above.
    let _ = quota::check_domain_db(&db_path);

    if kind == DomainKind::Roster && op_count(&store)? != before {
        // e2e: a crash between the DB commit and the render; the next start must heal it.
        #[cfg(feature = "e2e-hooks")]
        if std::env::var("SSHUB_E2E_CRASH_AFTER_COMMIT").as_deref() == Ok("render") {
            e2e_event(
                paths,
                "crash hook: exit 137 after the commit, before the render",
            );
            std::process::exit(137);
        }
        // render_after_commit: the cut member's line becomes its goodbye line before we exit. The steps
        // are independent: a failing one is logged and the render (the one that matters: sshd reads it)
        // still runs. (The goodbye stubs are written by the render itself.)
        if let Err(e) = ensure_share_dbs(paths) {
            eprintln!("sshub team-hub: spaces not opened after a roster change: {e:#}");
            e2e_event(paths, &format!("ensure_share_dbs failed: {e:#}"));
        }
        e2e_event(paths, "render after commit: start");
        match authkeys::render_after_commit(paths) {
            Ok(gen) => e2e_event(
                paths,
                &format!("render after commit: done generation {gen}"),
            ),
            Err(e) => {
                eprintln!("sshub team-hub: render after a roster change failed: {e:#}");
                e2e_event(paths, &format!("render after commit FAILED: {e:#}"));
            }
        }
    }
    round?;
    Ok(true)
}

/// `roster <team>` for a `--device` line: the roster's signed ops, read-only, to a member (the recovery
/// device included) whose machine has no roster yet and so cannot run a sync round (a round
/// authenticates the Hub from the roster itself). The client verifies the chain from the genesis it was
/// told, so nothing here is trusted. `Ok(false)` = refused with a Bye.
pub(crate) fn serve_roster<L: SyncLink>(
    paths: &ProfilePaths,
    device: &str,
    team: &DomainId,
    link: &mut L,
) -> Result<bool> {
    if !matches!(
        admit(paths, device, team)?,
        Admit::Ok {
            kind: DomainKind::Roster,
            ..
        }
    ) {
        link.send(&bye("not a member of this team"))?;
        return Ok(false);
    }
    let store = domain::open(paths, team, team, DomainKind::Roster)?;
    bootstrap::roster_door_serve(&store, link)?;
    Ok(true)
}

/// Creates the database of every space the roster holds, only through `domain::open_share`
/// (which refuses unless the roster holds the `ShareCreate` Applied). A space it refuses is
/// logged and skipped: a void create is not an error of the Hub.
pub fn ensure_share_dbs(paths: &ProfilePaths) -> Result<()> {
    let teams = domain::teams(paths)?;
    ensure!(teams.len() <= 1, "this Hub holds more than one team");
    let Some(team) = teams.first().copied() else {
        return Ok(());
    };
    let roster_db = domain::open(paths, &team, &team, DomainKind::Roster)?;
    let existing = domain::list(paths, &team)?;
    for space in roster::spaces(&roster_db)? {
        if existing.iter().any(|(d, _)| *d == space.share) {
            continue;
        }
        match domain::open_share(paths, &team, &space.share, &roster_db) {
            Ok(share) => {
                if let Err(e) = seed_share_devices(&share, &roster_db, &space.share) {
                    eprintln!(
                        "sshub team-hub: space {} not seeded: {e:#}",
                        space.share.hex()
                    );
                }
            }
            Err(e) => eprintln!(
                "sshub team-hub: space {} not opened: {e:#}",
                space.share.hex()
            ),
        }
    }
    Ok(())
}

/// An empty space log has no device table, and a round authenticates the peer against it: the creator
/// could not open the round that pushes the genesis (Hub side), and a member who has just joined could
/// not recognise the Hub (client side). The roster's `ShareCreate` names the creator and the relay with
/// their full keys: register those two until the genesis settles (the settle then owns the table).
pub(crate) fn seed_share_devices(
    share: &crate::store::LauncherStore,
    roster_db: &crate::store::LauncherStore,
    space: &DomainId,
) -> Result<()> {
    use crate::sync::oplog::{Attendance, DeviceKind, DeviceRole, OpBody, VerifiedBy};
    use sshub_sync_proto::team::TeamOp;
    if op_count(share)? != 0 {
        return Ok(());
    }
    for op in bootstrap::roster_ops(roster_db)? {
        let OpBody::Team(TeamOp::ShareCreate {
            share: s,
            creator,
            relay,
            ..
        }) = &op.body
        else {
            continue;
        };
        if s != space {
            continue;
        }
        share.sync_register_device(
            &creator.device,
            &creator.name,
            DeviceRole::Holder,
            Attendance::Attended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )?;
        share.sync_register_device(
            relay,
            "relay",
            DeviceRole::Mirror,
            Attendance::Unattended,
            DeviceKind::Terminal,
            VerifiedBy::Sas,
        )?;
        break;
    }
    // A restored Hub's spaces are empty too, and the first to push them is whichever admin ran the move,
    // not necessarily the creator: every active admin and owner may open the round that does it.
    let admins: Vec<String> = roster::members(roster_db)?
        .into_iter()
        .filter(|m| {
            matches!(m.state, roster::MemberState::Active)
                && matches!(
                    m.role,
                    sshub_sync_proto::team::Role::Admin | sshub_sync_proto::team::Role::Owner
                )
        })
        .map(|m| m.device)
        .collect();
    for d in roster_db.sync_devices()? {
        if admins.contains(&d.id) {
            share.sync_register_device(
                &d.public,
                &d.name,
                DeviceRole::Holder,
                Attendance::Attended,
                DeviceKind::Terminal,
                VerifiedBy::Sas,
            )?;
        }
    }
    Ok(())
}

/// The newest HubKey a client or the Hub accepts has a generation above the current pin, so an
/// older valid one replayed by a Hub cannot send members back to a retired Hub (crypto M4).
pub(crate) fn hubkey_acceptable(current_generation: u64, new: &HubRef) -> Result<()> {
    ensure!(
        new.generation > current_generation,
        "a HubKey of generation {} does not replace generation {current_generation}",
        new.generation
    );
    Ok(())
}

// ---- stdio -----------------------------------------------------------------------------------

/// Keep the real stdout for protocol frames and point fd 1 at stderr, so a stray print can never
/// corrupt the stream (same approach as `serve` in `cli/sync_cmd.rs`, which is private).
fn take_protocol_stdout() -> Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: dup/dup2 on the process's own standard descriptors; the new fd is owned by the File.
    unsafe {
        let fd = libc::dup(1);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("dup stdout");
        }
        if libc::dup2(2, 1) < 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err).context("redirect stdout to stderr");
        }
        Ok(File::from_raw_fd(fd))
    }
}

fn new_conn(limits: Limits) -> Result<Conn> {
    Ok(Conn::new(
        std::io::stdin(),
        take_protocol_stdout()?,
        limits,
        Arc::new(AtomicBool::new(false)),
    ))
}

// ---- entry points ----------------------------------------------------------------------------

/// e2e only: `<hub root>/team-hub/e2e-hooks.env` (lines `KEY=VALUE`, keys `SSHUB_E2E_*` only)
/// is applied before any hook is read. Without the feature the file is never looked at.
pub(crate) fn apply_e2e_hooks_file(paths: &ProfilePaths) {
    #[cfg(feature = "e2e-hooks")]
    if let Ok(text) = fs::read_to_string(authkeys::hub_dir(paths).join("e2e-hooks.env")) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.starts_with("SSHUB_E2E_") {
                    std::env::set_var(k.trim(), v.trim());
                }
            }
        }
    }
    #[cfg(not(feature = "e2e-hooks"))]
    let _ = paths;
}

pub fn main_serve(paths: &ProfilePaths, args: &[String]) -> Result<i32> {
    apply_e2e_hooks_file(paths);
    let mode = match parse_serve_args(args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("sshub team-serve: {e}");
            return Ok(2);
        }
    };
    let original = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    // A join waits minutes for a person; a sync round has the short default limits.
    let joining = matches!(mode, Mode::Invite(_)) || original.starts_with("join ");
    let mut conn = new_conn(if joining {
        relay::join_limits()
    } else {
        Limits::default()
    })?;
    // Every start renders: a crash between a commit and the file leaves nothing stale.
    match authkeys::render(paths) {
        Ok(gen) => e2e_event(paths, &format!("start render: generation {gen}")),
        Err(e) => {
            eprintln!("sshub team-hub: render failed: {e:#}");
            e2e_event(paths, &format!("start render FAILED: {e:#}"));
        }
    }
    let routed = match route(&mode, &original) {
        Ok(r) => r,
        Err(e) => {
            let _ = SyncLink::send(&mut conn, &bye("not allowed"));
            eprintln!("sshub team-serve: {e:#}");
            return Ok(1);
        }
    };
    match (routed, &mode) {
        (Route::Sync(dom), Mode::Device(device)) => {
            // A client that has finished its round and hung up must not take a render (or a store) in
            // progress down with it: sshd hangs up the forced command's session, and the default SIGHUP
            // would end the process between a commit and its render. Only here: every wait of a sync
            // round is bounded by the Conn limits (EOF on stdin ends a read at once, idle 30 s, round
            // 120 s). The join paths keep the default, they wait minutes on a unix socket and a vanished
            // joiner would otherwise hold its slot until the wait ran out.
            // SAFETY: setting a disposition to ignore; no handler code runs.
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            let secrets = crate::credentials::open_for_profile(paths);
            let hub_id = domain::hub_identity(paths, secrets.as_ref())?;
            Ok(if serve_domain(paths, &hub_id, device, &dom, &mut conn)? {
                0
            } else {
                1
            })
        }
        (Route::Roster(team), Mode::Device(device)) => {
            Ok(if serve_roster(paths, device, &team, &mut conn)? {
                0
            } else {
                1
            })
        }
        (Route::Admin(inv), Mode::Device(device)) => {
            relay::serve_admin(paths, device, &inv, &mut conn)
        }
        (Route::Joiner(inv), Mode::Invite(_)) => relay::serve_joiner(paths, &inv, &mut conn),
        _ => bail!("route does not match the key line"),
    }
}

/// Prints the pre-rendered stub for `--device`; never opens SQLite, ignores `SSH_ORIGINAL_COMMAND`.
pub fn main_goodbye(paths: &ProfilePaths, args: &[String]) -> Result<i32> {
    apply_e2e_hooks_file(paths);
    let [flag, id] = args else {
        eprintln!("usage: team-goodbye --device <id>");
        return Ok(2);
    };
    let Ok(id) = DomainId::parse(id) else {
        eprintln!("usage: team-goodbye --device <id>");
        return Ok(2);
    };
    if flag != "--device" {
        eprintln!("usage: team-goodbye --device <id>");
        return Ok(2);
    }
    let path = crate::team::goodbye::stub_path(paths, &id.hex())?;
    let Ok(text) = fs::read(&path) else {
        return Ok(1);
    };
    std::io::stdout().write_all(&text)?;
    Ok(0)
}

pub fn main_claim_serve(paths: &ProfilePaths, args: &[String]) -> Result<i32> {
    apply_e2e_hooks_file(paths);
    let restore = match args {
        [] => false,
        [f] if f == "--restore" => true,
        _ => {
            eprintln!("usage: team-claim-serve [--restore]");
            return Ok(2);
        }
    };
    if !authkeys::hub_dir(paths).join("claim.hash").exists() {
        eprintln!("Can't claim: this Hub is already set up.");
        return Ok(1);
    }
    let mut conn = new_conn(Limits::default())?;
    bootstrap::claim_serve(paths, restore, &mut conn)
}

pub fn main_hub_admin(paths: &ProfilePaths, args: &[String]) -> Result<i32> {
    let usage = "usage: team-hub init --address <host:port> [--restore --genesis <hex64>] [--json] | backup [--encrypt [--passphrase-file <path>]] [<file>] | restore [--passphrase-file <path>] <file>";
    match args.first().map(String::as_str) {
        Some("init") => {
            let (mut address, mut restore, mut json_out, mut genesis) = (None, false, false, None);
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--address" => address = it.next().cloned(),
                    "--restore" => restore = true,
                    "--genesis" => genesis = it.next().cloned(),
                    "--json" => json_out = true,
                    _ => {
                        eprintln!("{usage}");
                        return Ok(2);
                    }
                }
            }
            let Some(address) = address else {
                eprintln!("{usage}");
                return Ok(2);
            };
            let genesis = match (restore, genesis) {
                (true, Some(g)) => match bootstrap::hex_fixed::<32>(&g, "--genesis") {
                    Ok(g) => Some(g),
                    Err(e) => {
                        eprintln!("sshub team-hub init: {e}");
                        return Ok(2);
                    }
                },
                (true, None) => {
                    eprintln!("sshub team-hub init: --restore needs --genesis <hex64> (from `team export-roster` or an invite link)");
                    return Ok(2);
                }
                (false, Some(_)) => {
                    eprintln!("sshub team-hub init: --genesis belongs to --restore only");
                    return Ok(2);
                }
                (false, None) => None,
            };
            if authkeys::genesis_stored(paths)? {
                eprintln!("Can't initialise: this Hub already has a team.");
                return Ok(1);
            }
            let claim = bootstrap::hub_init(paths, &address, restore, genesis)?;
            let line = bootstrap::claim_encode(&claim);
            if json_out {
                println!(
                    "{}",
                    json!({"claim": line, "hub_fp": hex::encode(claim.hub_fp),
                           "hub_device": claim.hub_device, "hub_pub": {"ed25519_pub": hex::encode(claim.hub_pub.ed25519_pub),
                                       "x25519_pub": hex::encode(claim.hub_pub.x25519_pub),
                                       "mlkem_pub": b64_encode(&claim.hub_pub.mlkem_pub)},
                           "genesis": claim.genesis.map(hex::encode),
                           "address": address, "restore": restore})
                );
            } else {
                println!("{line}");
            }
            Ok(0)
        }
        Some("backup") => {
            let mut encrypt = false;
            let mut out = None;
            let mut pass_file = None;
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--encrypt" => encrypt = true,
                    "--passphrase-file" => pass_file = it.next().map(PathBuf::from),
                    f if !f.starts_with("--") && out.is_none() => out = Some(PathBuf::from(f)),
                    _ => {
                        eprintln!("{usage}");
                        return Ok(2);
                    }
                }
            }
            let out = out.unwrap_or_else(|| {
                paths
                    .root
                    .join(format!("team-hub-backup-{}.bak", crate::store::now_ts()))
            });
            if pass_file.is_some() && !encrypt {
                eprintln!("{usage}");
                return Ok(2);
            }
            backup(paths, &out, encrypt, pass_file.as_deref())?;
            println!("{}", out.display());
            Ok(0)
        }
        Some("restore") => {
            let (pass_file, file) = match &args[1..] {
                [file] => (None, file),
                [f, pf, file] if f == "--passphrase-file" => (Some(Path::new(pf)), file),
                _ => {
                    eprintln!("{usage}");
                    return Ok(2);
                }
            };
            restore(paths, Path::new(file), pass_file)?;
            Ok(0)
        }
        _ => {
            eprintln!("{usage}");
            Ok(2)
        }
    }
}

// ---- backup and restore ----------------------------------------------------------------------

const PLAIN_MAGIC: &[u8; 8] = b"SSHTHB1\0";
const ENC_MAGIC: &[u8; 8] = b"SSHTHBE1";
const SECRET_ENTRY: &str = "team-hub-key";
const HUB_FILES: [&str; 3] = [
    "device.key",
    "ssh-host-keys/ssh_host_ed25519_key",
    "ssh-host-keys/ssh_host_ed25519_key.pub",
];

fn entry_ok(name: &str) -> bool {
    if HUB_FILES.iter().any(|f| name == format!("team-hub/{f}")) || name == "secret/team-hub-key" {
        return true;
    }
    let mut parts = name.split('/');
    let (Some("teams"), Some(team), Some(file), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    DomainId::parse(team).is_ok()
        && (file == "roster.db"
            || file
                .strip_prefix("share-")
                .and_then(|r| r.strip_suffix(".db"))
                .is_some_and(|id| DomainId::parse(id).is_ok()))
}

fn encode_entries(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = PLAIN_MAGIC.to_vec();
    for (name, data) in entries {
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(data.len() as u64).to_be_bytes());
        out.extend_from_slice(data);
    }
    out.extend_from_slice(&0u16.to_be_bytes());
    out
}

fn decode_entries(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut rest = bytes
        .strip_prefix(&PLAIN_MAGIC[..])
        .context("not a team-hub backup")?;
    let mut out = Vec::new();
    loop {
        ensure!(rest.len() >= 2, "backup is cut short");
        let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
        rest = &rest[2..];
        if n == 0 {
            ensure!(rest.is_empty(), "backup has trailing bytes");
            return Ok(out);
        }
        ensure!(rest.len() >= n + 8, "backup is cut short");
        let name = std::str::from_utf8(&rest[..n])
            .context("bad entry name")?
            .to_string();
        let len = u64::from_be_bytes(rest[n..n + 8].try_into().expect("8 bytes")) as usize;
        rest = &rest[n + 8..];
        ensure!(rest.len() >= len, "backup is cut short");
        ensure!(
            entry_ok(&name),
            "backup holds an entry this Hub does not restore: {name}"
        );
        out.push((name, rest[..len].to_vec()));
        rest = &rest[len..];
    }
}

fn derive_backup_key(passphrase: &str, salt: &[u8; 16]) -> Result<[u8; 32]> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(key)
}

fn encrypt_backup(plain: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::XChaCha20Poly1305;
    use rand_core::{OsRng, RngCore};
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let key = derive_backup_key(passphrase, &salt)?;
    let mut out = ENC_MAGIC.to_vec();
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    let ct = XChaCha20Poly1305::new((&key).into())
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: plain,
                aad: &out,
            },
        )
        .map_err(|_| anyhow::anyhow!("encrypt failed"))?;
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decrypt_backup(blob: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::XChaCha20Poly1305;
    ensure!(blob.len() > 8 + 16 + 24 + 16, "backup is cut short");
    let header = &blob[..8 + 16 + 24];
    let salt: [u8; 16] = header[8..24].try_into().expect("16 bytes");
    let nonce: [u8; 24] = header[24..48].try_into().expect("24 bytes");
    let key = derive_backup_key(passphrase, &salt)?;
    XChaCha20Poly1305::new((&key).into())
        .decrypt(
            (&nonce).into(),
            Payload {
                msg: &blob[48..],
                aad: header,
            },
        )
        .map_err(|_| anyhow::anyhow!("wrong passphrase or damaged backup"))
}

/// The environment answers only in an `e2e-hooks` build: a release Hub never reads a secret from
/// the environment (`docker inspect`, `/proc/<pid>/environ`, compose files).
pub(crate) fn passphrase_from_env() -> Option<String> {
    #[cfg(feature = "e2e-hooks")]
    return std::env::var("SSHUB_TEAM_HUB_PASSPHRASE").ok();
    #[cfg(not(feature = "e2e-hooks"))]
    None
}

/// A regular file (not a link) with no group or other access; the content is never logged.
pub(crate) fn read_passphrase_file(path: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    ensure!(meta.is_file(), "the passphrase file must be a regular file");
    ensure!(
        meta.permissions().mode() & 0o077 == 0,
        "the passphrase file must be mode 0600 (chmod 600 {})",
        path.display()
    );
    let text = fs::read_to_string(path).context("read the passphrase file")?;
    Ok(text.trim_end_matches(['\n', '\r']).to_string())
}

/// File, e2e environment, or the terminal; `confirm` asks twice (a new backup).
fn get_passphrase(file: Option<&Path>, confirm: bool) -> Result<String> {
    if let Some(f) = file {
        return read_passphrase_file(f);
    }
    if let Some(p) = passphrase_from_env() {
        return Ok(p);
    }
    let p = ask_tty("Backup passphrase: ")?;
    if confirm {
        ensure!(
            ask_tty("Repeat passphrase: ")? == p,
            "the two passphrases differ"
        );
    }
    Ok(p)
}

/// Echo off on the controlling terminal.
fn ask_tty(prompt: &str) -> Result<String> {
    use std::os::fd::AsRawFd;
    let mut tty = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("a passphrase needs a terminal (or --passphrase-file)")?;
    let fd = tty.as_raw_fd();
    // SAFETY: termios calls on a descriptor this function owns; the old mode is restored.
    let old = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        ensure!(libc::tcgetattr(fd, &mut t) == 0, "not a terminal");
        let old = t;
        t.c_lflag &= !libc::ECHO;
        libc::tcsetattr(fd, libc::TCSANOW, &t);
        old
    };
    let _ = write!(tty, "{prompt}");
    let mut line = String::new();
    let mut byte = [0u8; 1];
    while tty.read(&mut byte)? == 1 && byte[0] != b'\n' {
        line.push(byte[0] as char);
    }
    // SAFETY: restoring the mode read above.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
    let _ = writeln!(tty);
    Ok(line)
}

fn collect_backup(
    paths: &ProfilePaths,
    secrets: &dyn PasswordStore,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let scratch = tempfile::tempdir_in(&paths.root).context("scratch directory")?;
    for team in domain::teams(paths)? {
        for (dom, kind) in domain::list(paths, &team)? {
            let store = domain::open(paths, &team, &dom, kind)?;
            let copy = scratch.path().join(format!("{}.db", dom.hex()));
            // A consistent snapshot taken under a read lock: writers keep running (WAL).
            store.with_conn(|c| {
                c.execute("VACUUM INTO ?1", [copy.to_string_lossy().as_ref()])?;
                Ok(())
            })?;
            let file = domain_db_path(paths, &team, &dom);
            let name = format!(
                "teams/{}/{}",
                team.hex(),
                file.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
            );
            entries.push((name, fs::read(&copy)?));
        }
    }
    for f in HUB_FILES {
        if let Ok(bytes) = fs::read(authkeys::hub_dir(paths).join(f)) {
            entries.push((format!("team-hub/{f}"), bytes));
        }
    }
    if let Some(secret) = secrets.get(SECRET_ENTRY)? {
        entries.push(("secret/team-hub-key".to_string(), secret.into_bytes()));
    }
    Ok(entries)
}

/// Backup with its inputs explicit (tests and `backup`): every database through `VACUUM INTO`
/// (a consistent snapshot under a read lock, not a copy of a live WAL), plus the Hub's keys.
/// Written 0600; `passphrase` wraps it.
pub(crate) fn backup_with(
    paths: &ProfilePaths,
    secrets: &dyn PasswordStore,
    out: &Path,
    passphrase: Option<&str>,
) -> Result<()> {
    let plain = encode_entries(&collect_backup(paths, secrets)?);
    let bytes = match passphrase {
        Some(p) => encrypt_backup(&plain, p)?,
        None => plain,
    };
    // Created inside a 0700 directory, 0600 before it moves into place: never world-readable.
    use std::os::unix::fs::PermissionsExt;
    let dir = out
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let scratch = tempfile::tempdir_in(dir).context("scratch directory next to the backup")?;
    let tmp = scratch.path().join("backup");
    fs::write(&tmp, &bytes)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, out).with_context(|| format!("place {}", out.display()))
}

pub fn backup(
    paths: &ProfilePaths,
    out: &Path,
    encrypt: bool,
    pass_file: Option<&Path>,
) -> Result<()> {
    let secrets = crate::credentials::open_for_profile(paths);
    let pass = if encrypt {
        let p = get_passphrase(pass_file, true)?;
        ensure!(!p.is_empty(), "an empty passphrase protects nothing");
        Some(p)
    } else {
        None
    };
    backup_with(paths, secrets.as_ref(), out, pass.as_deref())
}

pub(crate) fn restore_with(
    paths: &ProfilePaths,
    secrets: &dyn PasswordStore,
    file: &Path,
    passphrase: Option<&str>,
) -> Result<()> {
    let mut bytes = fs::read(file).with_context(|| format!("read {}", file.display()))?;
    if bytes.starts_with(ENC_MAGIC) {
        let p = passphrase.context("this backup is encrypted: a passphrase is needed")?;
        bytes = decrypt_backup(&bytes, p)?;
    }
    let entries = decode_entries(&bytes)?;
    // Check every database before anything is replaced.
    let stage = tempfile::tempdir_in(&paths.root).context("staging directory")?;
    let mut staged = Vec::new();
    for (i, (name, data)) in entries.iter().enumerate() {
        if !name.ends_with(".db") {
            continue;
        }
        let p = stage.path().join(format!("{i}.db"));
        fs::write(&p, data)?;
        let conn =
            rusqlite::Connection::open_with_flags(&p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let verdict: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(verdict == "ok", "backup holds a damaged database: {name}");
        staged.push((name.clone(), p));
    }
    // The restored database may be older than what the last render saw.
    authkeys::reset_generation(paths)?;
    for (name, p) in &staged {
        let rel = Path::new(name);
        let dst = paths.root.join(rel);
        let dir = dst.parent().context("entry has no directory")?;
        fs::create_dir_all(dir)?;
        crate::secure_fs::restrict_dir(dir);
        // The old file and its sidecars go; leftovers of a newer WAL must not replay on the copy.
        for suffix in ["", "-wal", "-shm"] {
            let mut old = dst.clone().into_os_string();
            old.push(suffix);
            let _ = fs::remove_file(PathBuf::from(old));
        }
        // Spaces the backup does not know are not part of the state it restores.
        if name.ends_with("/roster.db") {
            for e in fs::read_dir(dir)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let ours = |n: &str| entries.iter().any(|(en, _)| en.ends_with(&format!("/{n}")));
                if n.starts_with("share-")
                    && !ours(n.trim_end_matches("-wal").trim_end_matches("-shm"))
                {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        fs::rename(p, &dst).with_context(|| format!("place {name}"))?;
        crate::secure_fs::restrict_file(&dst);
    }
    for (name, data) in &entries {
        if let Some(f) = name.strip_prefix("team-hub/") {
            let dst = authkeys::hub_dir(paths).join(f);
            fs::create_dir_all(dst.parent().expect("has a parent"))?;
            authkeys::write_atomic(&dst, data, 0o600)?;
        } else if name == "secret/team-hub-key" {
            secrets.set(
                SECRET_ENTRY,
                &String::from_utf8(data.clone()).context("bad secret")?,
            )?;
        }
    }
    authkeys::render(paths)?;
    Ok(())
}

pub fn restore(paths: &ProfilePaths, file: &Path, pass_file: Option<&Path>) -> Result<()> {
    let secrets = crate::credentials::open_for_profile(paths);
    let encrypted = fs::read(file)
        .map(|b| b.starts_with(ENC_MAGIC))
        .unwrap_or(false);
    let pass = if encrypted {
        Some(get_passphrase(pass_file, false)?)
    } else {
        None
    };
    restore_with(paths, secrets.as_ref(), file, pass.as_deref())
}
