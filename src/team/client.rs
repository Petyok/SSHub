//! The member side of the Hub: one round per domain (roster first, then every space), the
//! rollback warning (plan 3.4b), the persisted outcome of the last round, the inputs of
//! `team status`, and the background thread.
//!
//! Nothing here ever refuses a member because of someone else: an absent device, a Hub that went
//! back in time or a Hub that cannot be reached end in a line of text, never a block.

use std::cell::Cell;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sshub_sync_proto::team::{DomainId, HubRef, ShareId, TeamId};

use crate::profile::ProfilePaths;
use crate::store::{now_ts, LauncherStore};
use crate::sync::client::TransportError;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::DeviceId;
use crate::sync::protocol::{run_round_in, RoundDomain, RoundSummary, TeamRoundError};
use crate::sync::transport::{Conn, Limits};
use crate::team::status::{RollbackNotice, Verdict};
use crate::team::{agent, bootstrap, domain, goodbye, hub, roster, seen};

/// How often the background thread runs a pass over every team.
const BACKGROUND_PERIOD: Duration = Duration::from_secs(10 * 60);
/// The goodbye door prints a few lines; this is a ceiling, not a target.
const GOODBYE_MAX_BYTES: u64 = 4096;
const GOODBYE_WITHIN: Duration = Duration::from_secs(8);

pub type Heads = Vec<(DeviceId, u64, [u8; 32])>;

pub struct TeamRoundReport {
    pub team: TeamId,
    pub per_space: Vec<(ShareId, Result<RoundSummary, String>)>,
    pub roster: Result<RoundSummary, String>,
    pub hub_reachable: bool,
    pub update_needed: Option<u16>,
    /// The Hub announced older heads than this member last saw (plan 3.4b). Informational.
    pub rollback: Option<RollbackNotice>,
}

/// The outcome of the last round, persisted in `<team_dir>/last_round.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRound {
    pub at: i64,
    pub ok: bool,
    pub hub_reachable: bool,
    pub update_needed: Option<u16>,
}

/// What `last_round.json` holds: [`LastRound`] plus what `team status` needs besides it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stored {
    #[serde(flatten)]
    pub(crate) last: LastRound,
    /// Start of the current run of unreachable rounds.
    pub(crate) unreachable_since: Option<i64>,
    /// Domains (hex16) on which the Hub showed older heads than this member's record.
    pub(crate) rollback: Option<Vec<String>>,
    /// A goodbye stub that verified against the roster this device holds.
    pub(crate) goodbye: Option<String>,
}

/// The pinned Hub: the generation the known_hosts file of this team belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HubPin {
    generation: u64,
    address: String,
    ssh_fp: String,
}

/// Where a round connects.
pub(crate) struct Target {
    pub addr: String,
    pub known_hosts: PathBuf,
}

/// The ways a round reaches the Hub; production is ssh, tests run the Hub side in-process.
pub(crate) trait Hubward {
    /// Run `f` over a connection to the Hub for `sync <domain>`.
    fn dial(
        &self,
        target: &Target,
        domain: &DomainId,
        f: &mut dyn FnMut(&mut Conn) -> Result<RoundSummary>,
    ) -> Result<RoundSummary, agent::DialError>;
    /// Run `f` over a connection to the Hub's roster door (`roster <team>`).
    fn fetch_roster(
        &self,
        target: &Target,
        team: &TeamId,
        f: &mut dyn FnMut(&mut Conn) -> Result<()>,
    ) -> Result<(), TransportError>;
    /// Pin the Hub's host key for a new Hub generation (scan, compare with `fp`, write the file).
    fn pin(&self, addr: &str, fp: &[u8; 32], known_hosts: &Path) -> Result<()>;
    /// The goodbye door's text.
    fn goodbye(&self, target: &Target) -> Result<String>;
    /// Push `build()`'s signed ops through the claim door of the Hub `claim` names (a restore chain; the
    /// team's `known_hosts` must already hold that Hub's key).
    fn claim_push(
        &self,
        paths: &ProfilePaths,
        team: &TeamId,
        claim: &bootstrap::ClaimString,
        build: &mut dyn FnMut() -> Result<Vec<crate::sync::wire::SignedOpBytes>>,
    ) -> Result<()>;
}

pub(crate) struct SshHub<'a> {
    pub agent: &'a agent::AgentEnv,
    pub cancel: &'a Arc<AtomicBool>,
}

impl Hubward for SshHub<'_> {
    fn dial(
        &self,
        target: &Target,
        domain: &DomainId,
        f: &mut dyn FnMut(&mut Conn) -> Result<RoundSummary>,
    ) -> Result<RoundSummary, agent::DialError> {
        let argv = agent::hardened_argv(
            &target.addr,
            self.agent,
            &target.known_hosts,
            &format!("sync {}", domain.hex()),
        );
        agent::run_ssh_detail(argv, self.cancel, Limits::default(), |conn| f(conn))
    }

    fn fetch_roster(
        &self,
        target: &Target,
        team: &TeamId,
        f: &mut dyn FnMut(&mut Conn) -> Result<()>,
    ) -> Result<(), TransportError> {
        let argv = agent::hardened_argv(
            &target.addr,
            self.agent,
            &target.known_hosts,
            &format!("roster {}", team.hex()),
        );
        agent::run_ssh(argv, self.cancel, Limits::default(), |conn| f(conn))
    }

    fn pin(&self, addr: &str, fp: &[u8; 32], known_hosts: &Path) -> Result<()> {
        bootstrap::pin_hub_host_key(addr, fp, known_hosts)
    }

    fn claim_push(
        &self,
        paths: &ProfilePaths,
        team: &TeamId,
        claim: &bootstrap::ClaimString,
        build: &mut dyn FnMut() -> Result<Vec<crate::sync::wire::SignedOpBytes>>,
    ) -> Result<()> {
        bootstrap::claim_dial(paths, team, claim, build)
    }

    fn goodbye(&self, target: &Target) -> Result<String> {
        // The forced command ignores the command text; it only has to be one word.
        let argv = agent::hardened_argv(&target.addr, self.agent, &target.known_hosts, "goodbye");
        agent::run_ssh_text(argv, GOODBYE_MAX_BYTES, GOODBYE_WITHIN)
    }
}

// ---- persistence -----------------------------------------------------------------------------

fn last_path(paths: &ProfilePaths, team: &TeamId) -> PathBuf {
    domain::team_dir(paths, team).join("last_round.json")
}

fn pin_path(paths: &ProfilePaths, team: &TeamId) -> PathBuf {
    domain::team_dir(paths, team).join("hub_pin.json")
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn read_stored(paths: &ProfilePaths, team: &TeamId) -> Result<Option<Stored>> {
    read_json(&last_path(paths, team))
}

pub fn last_round(paths: &ProfilePaths, team: &TeamId) -> Result<Option<LastRound>> {
    Ok(read_stored(paths, team)?.map(|s| s.last))
}

/// The rollback notice of the last round, for `team status` (null when the last round showed no
/// regression).
pub fn last_rollback(paths: &ProfilePaths, team: &TeamId) -> Result<Option<RollbackNotice>> {
    Ok(read_stored(paths, team)?
        .and_then(|s| s.rollback)
        .map(|domains| RollbackNotice { domains }))
}

// ---- rollback record (plan 3.4b) -------------------------------------------------------------

// `migrate_team` creates this table too; IF NOT EXISTS makes the two agree whoever runs first.
const HEADS_DDL: &str = "CREATE TABLE IF NOT EXISTS team_hub_heads \
    (device_id TEXT PRIMARY KEY, seq INTEGER NOT NULL, op_hash BLOB NOT NULL)";

pub(crate) fn read_heads(store: &LauncherStore) -> Result<Heads> {
    store.with_conn(|conn| {
        conn.execute(HEADS_DDL, [])?;
        let mut st = conn.prepare("SELECT device_id, seq, op_hash FROM team_hub_heads")?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(d, seq, h)| {
                let hash: [u8; 32] = h
                    .try_into()
                    .map_err(|_| anyhow!("team_hub_heads holds a hash of the wrong length"))?;
                Ok((d, seq as u64, hash))
            })
            .collect()
    })
}

fn write_heads(store: &LauncherStore, heads: &Heads) -> Result<()> {
    store.with_conn(|conn| {
        conn.execute(HEADS_DDL, [])?;
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM team_hub_heads", [])?;
        for (device, seq, hash) in heads {
            tx.execute(
                "INSERT INTO team_hub_heads (device_id, seq, op_hash) VALUES (?1, ?2, ?3)",
                rusqlite::params![device, *seq as i64, hash.as_slice()],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// Devices whose chain the Hub shows below what this member last saw (a lower seq, no chain at
/// all, or the same seq with a different hash). A Hub that is merely ahead is no regression.
pub(crate) fn regressions(record: &Heads, hub_heads: &Heads) -> Vec<DeviceId> {
    record
        .iter()
        .filter(
            |(device, seq, hash)| match hub_heads.iter().find(|(d, ..)| d == device) {
                None => true,
                Some((_, hub_seq, hub_hash)) => {
                    hub_seq < seq || (hub_seq == seq && hub_hash != hash)
                }
            },
        )
        .map(|(device, ..)| device.clone())
        .collect()
}

// ---- one domain ------------------------------------------------------------------------------

struct Outcome {
    result: Result<RoundSummary, String>,
    /// No hello: nothing reached the Hub.
    offline: bool,
    /// The reason text of an offline result, for the goodbye check.
    /// ssh ended with status 0 before any hello: the Hub's goodbye door (typed, from the transport).
    goodbye_door: bool,
    too_old: Option<u16>,
    regressed: bool,
}

struct Ctx<'a> {
    store: &'a LauncherStore,
    id: &'a DeviceIdentity,
    peer: &'a DeviceId,
    domain: DomainId,
    kind: DomainKind,
    min_format: u16,
    now: i64,
    target: &'a Target,
    hub: &'a dyn Hubward,
    /// See `round_with`: the relay a retired-Hub round may talk to although it is revoked.
    retired_peer: Option<DeviceId>,
}

fn one_domain(c: &Ctx<'_>) -> Result<Outcome> {
    let record = read_heads(c.store)?;
    let too_old = Cell::new(None);
    let res = c.hub.dial(c.target, &c.domain, &mut |conn| {
        let mut sink = seen::client_sink(c.store, c.id, c.domain, c.now);
        if c.kind == DomainKind::Roster {
            sink = sink.immediate();
        }
        let dom = RoundDomain {
            id: c.domain,
            kind: c.kind,
            team_format: crate::team::team_format(),
            min_format: c.min_format,
            seen: Some(&sink),
            accept_revoked_peer: c.retired_peer.clone(),
        };
        run_round_in(conn, c.store, c.id, c.peer, &dom).inspect_err(|e| {
            if let Some(TeamRoundError::FormatTooOld { min }) = e.downcast_ref::<TeamRoundError>() {
                too_old.set(Some(*min));
            }
        })
    });
    Ok(match res {
        Ok(summary) => {
            let regressed = !regressions(&record, &summary.peer_heads).is_empty();
            // The exchange is symmetric: the Hub now holds what this member holds.
            write_heads(c.store, &c.store.sync_chain_heads()?)?;
            Outcome {
                result: Ok(summary),
                offline: false,
                goodbye_door: false,
                too_old: None,
                regressed,
            }
        }
        Err(d) => {
            let goodbye_door = d.exited_clean_without_hello;
            let e = d.error;
            let offline = matches!(e, TransportError::Offline(_));
            let reason = match &e {
                TransportError::Offline(r) | TransportError::Failed(r) => r.clone(),
            };
            Outcome {
                result: Err(match too_old.get() {
                    Some(min) => format!("update needed: {min}"),
                    None => reason.clone(),
                }),
                offline: offline && too_old.get().is_none(),
                goodbye_door,
                too_old: too_old.get(),
                regressed: false,
            }
        }
    })
}

// ---- Hub pin (design 4.6: a Hub moves only upward) -------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PinMove {
    /// First round: the known_hosts written at create or join belongs to this tip.
    Init,
    Keep,
    /// The chain tip is a newer generation: pin its key.
    Repin,
    /// The tip is not above the pin: stay where we are.
    Refused,
}

fn hub_ref(tip: &roster::HubRow) -> HubRef {
    HubRef {
        address: tip.address.clone(),
        ssh_fp: tip.ssh_fp,
        generation: tip.generation,
        prev: None,
    }
}

pub(crate) fn pin_move(pin_generation: Option<u64>, tip: &roster::HubRow) -> PinMove {
    match pin_generation {
        None => PinMove::Init,
        Some(g) if g == tip.generation => PinMove::Keep,
        Some(g) => match hub::hubkey_acceptable(g, &hub_ref(tip)) {
            Ok(()) => PinMove::Repin,
            Err(_) => PinMove::Refused,
        },
    }
}

fn pin_of(tip: &roster::HubRow) -> HubPin {
    HubPin {
        generation: tip.generation,
        address: tip.address.clone(),
        ssh_fp: hex::encode(tip.ssh_fp),
    }
}

// ---- the round -------------------------------------------------------------------------------

pub fn round(paths: &ProfilePaths, team: &TeamId) -> Result<TeamRoundReport> {
    round_cancellable(paths, team, &Arc::new(AtomicBool::new(false)))
}

fn round_cancellable(
    paths: &ProfilePaths,
    team: &TeamId,
    cancel: &Arc<AtomicBool>,
) -> Result<TeamRoundReport> {
    let secrets = crate::credentials::open_for_profile(paths);
    let id = domain::identity(paths, secrets.as_ref(), team)?;
    agent::with_key(&id, |agent| {
        round_over(paths, team, &id, now_ts(), &SshHub { agent, cancel })
    })
}

/// What every device last told the Hub about its team format (admin only: the Hub answers only
/// an admin). One roster round; the frame rides in that round's `TeamSeen`.
pub fn policy_formats(
    paths: &ProfilePaths,
    team: &TeamId,
) -> Result<Vec<crate::sync::protocol::DeviceFormat>> {
    let secrets = crate::credentials::open_for_profile(paths);
    let id = domain::identity(paths, secrets.as_ref(), team)?;
    let cancel = Arc::new(AtomicBool::new(false));
    agent::with_key(&id, |agent| {
        policy_formats_over(
            paths,
            team,
            &id,
            now_ts(),
            &SshHub {
                agent,
                cancel: &cancel,
            },
        )
    })
}

pub(crate) fn policy_formats_over(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    now: i64,
    hub: &dyn Hubward,
) -> Result<Vec<crate::sync::protocol::DeviceFormat>> {
    let report = round_over(paths, team, id, now, hub)?;
    match report.roster {
        Ok(summary) => Ok(summary.formats),
        Err(why) => bail!("Can't read the device formats: {why}"),
    }
}

pub(crate) fn round_over(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    now: i64,
    hub: &dyn Hubward,
) -> Result<TeamRoundReport> {
    round_with(paths, team, id, now, hub, true)
}

/// A round that stays with the Hub this device is pinned to even when the chain tip names a newer one:
/// the move of a team to a new Hub first delivers its `HubKey` to the OLD Hub, so members still there
/// can follow it.
pub(crate) fn round_pinned(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    now: i64,
    hub: &dyn Hubward,
) -> Result<TeamRoundReport> {
    round_with(paths, team, id, now, hub, false)
}

/// The relay device of the Hub of `generation` (any row, valid or not: it is the one that generation was).
fn relay_of_generation(store: &LauncherStore, generation: u64) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT relay_device FROM team_hub WHERE generation = ?1",
            [generation as i64],
            |r| r.get(0),
        )
        .optional()?)
    })
}

fn round_with(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    now: i64,
    hub: &dyn Hubward,
    follow_tip: bool,
) -> Result<TeamRoundReport> {
    let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
    let policy = roster::policy(&roster_store)?;
    let tip = roster::hub(&roster_store)?;
    let known_hosts = domain::team_dir(paths, team).join("known_hosts");
    let previous = read_stored(paths, team)?;

    let mut report = TeamRoundReport {
        team: *team,
        per_space: Vec::new(),
        roster: Err(String::new()),
        hub_reachable: true,
        update_needed: None,
        rollback: None,
    };
    let spaces: Vec<ShareId> = domain::list(paths, team)?
        .into_iter()
        .filter(|(_, kind)| *kind == DomainKind::Share)
        .map(|(d, _)| d)
        .collect();

    // The policy asks for a newer build than this one: say so without dialling.
    if policy.min_format > crate::team::team_format() {
        report.update_needed = Some(policy.min_format);
        skip_all(
            &mut report,
            &spaces,
            &format!("update needed: {}", policy.min_format),
        );
        return finish(paths, team, now, previous, report, None);
    }

    let pin: Option<HubPin> = read_json(&pin_path(paths, team))?;
    let mut active = pin.clone().unwrap_or_else(|| pin_of(&tip));
    match pin_move(pin.as_ref().map(|p| p.generation), &tip) {
        PinMove::Init if !follow_tip => bail!("this device has not talked to a Hub yet"),
        PinMove::Init => write_private(&pin_path(paths, team), &serde_json::to_vec(&active)?)?,
        PinMove::Keep | PinMove::Refused | PinMove::Repin if !follow_tip => {}
        PinMove::Keep | PinMove::Refused => {}
        PinMove::Repin => match hub.pin(&tip.address, &tip.ssh_fp, &known_hosts) {
            Ok(()) => {
                active = pin_of(&tip);
                write_private(&pin_path(paths, team), &serde_json::to_vec(&active)?)?;
            }
            Err(e) => {
                report.hub_reachable = false;
                skip_all(
                    &mut report,
                    &spaces,
                    &format!("the Hub moved and its key could not be pinned: {e:#}"),
                );
                return finish(paths, team, now, previous, report, None);
            }
        },
    }
    let target = Target {
        addr: active.address,
        known_hosts,
    };
    // Where the round goes decides whom it talks to: the tip's relay, or the pinned generation's own.
    let peer = if follow_tip {
        tip.relay.clone()
    } else {
        pin.as_ref()
            .and_then(|p| relay_of_generation(&roster_store, p.generation).transpose())
            .transpose()?
            .unwrap_or_else(|| tip.relay.clone())
    };
    // The round with the Hub being retired (hub-rekey's old-pin round, the only caller with
    // follow_tip = false): the projection of the HubKey this device just appended already marks that
    // Hub's relay `revoked`, so the handshake is told, for this one round and this one device id, to let
    // it through. No state is touched.
    let retired_peer = (!follow_tip).then(|| peer.clone());
    let mut regressed: Vec<String> = Vec::new();
    let mut goodbye_stub = None;

    let go = |store: &LauncherStore, domain: DomainId, kind: DomainKind| {
        one_domain(&Ctx {
            store,
            id,
            peer: &peer,
            domain,
            kind,
            min_format: policy.min_format,
            now,
            target: &target,
            hub,
            retired_peer: retired_peer.clone(),
        })
    };

    let mut first = go(&roster_store, *team, DomainKind::Roster)?;
    // The seen record (what this device holds, for the admins' removal receipts) is offered at the start
    // of a round, before the tails move, so a round that PULLED ops would report them only one round
    // later. A second, cheap roster round (heads equal, one record exchanged) reports them now.
    if first.result.as_ref().is_ok_and(|s| s.received > 0) {
        let again = go(&roster_store, *team, DomainKind::Roster)?;
        if again.result.is_ok() {
            first = again;
        }
    }
    if first.regressed {
        regressed.push(team.hex());
    }
    report.hub_reachable = !first.offline;
    report.update_needed = first.too_old;
    // A cut device reaches the goodbye door, whose text is not a frame: ssh exits 0 with no hello (a
    // plain outage exits 255). The transport says so (`goodbye_door`); the stub's own verification
    // against the roster this device holds is what makes it count.
    if first.offline && first.goodbye_door {
        goodbye_stub = hub
            .goodbye(&target)
            .ok()
            // It must name THIS device and be proven by the roster this device holds.
            .filter(|text| {
                goodbye::stub_device(text).as_deref() == Some(id.public().device_id().as_str())
                    && goodbye::verify_stub(text, &roster_store)
            });
    }
    let stop = first.offline || first.too_old.is_some();
    let why = first.result.clone().err().unwrap_or_default();
    report.roster = first.result;
    if stop {
        skip_spaces(&mut report, &spaces, &why);
    } else {
        // Every active space of the roster, not only the ones already on disk: a space created after
        // this member joined, or one he is granted later, arrives by its first round. Whether this
        // device is a member lives in the space's own log, so the Hub decides (it refuses a stranger
        // with NOT_SPACE_MEMBER) and that refusal is silence, not a failure: a space this device has no
        // part in (or lost) is neither synced nor reported, and nothing already on disk is deleted.
        let on_disk: Vec<ShareId> = spaces.clone();
        let wanted: Vec<ShareId> = roster::spaces(&roster_store)?
            .into_iter()
            .filter(|s| s.state == "active")
            .map(|s| s.share)
            .collect();
        for share in &wanted {
            // `open_share` (not a raw open) writes the genesis rule's `share_creator`; an empty log (a
            // member who has just joined) gets the creator and the relay from the roster's `ShareCreate`,
            // because a round authenticates the Hub from the log's own device table and the log is empty.
            let opened = domain::open_share(paths, team, share, &roster_store).and_then(|s| {
                hub::seed_share_devices(&s, &roster_store, share)?;
                Ok(s)
            });
            let out = match opened {
                Ok(store) => {
                    let mut out = go(&store, *share, DomainKind::Share)?;
                    // A restored owner/admin device that is not in this space yet (its rejoin failed or
                    // never ran, Q8): now that the space log is read, sign its own addition (no network)
                    // and push it in this same round. Idempotent: once the add is in the log the device
                    // is no longer eligible.
                    if out.result.is_ok()
                        && self_add_pending(paths, team, id, &roster_store, &store)
                    {
                        let again = go(&store, *share, DomainKind::Share)?;
                        if again.result.is_ok() {
                            out = again;
                        }
                    }
                    out
                }
                Err(e) => Outcome {
                    result: Err(format!("{e:#}")),
                    offline: false,
                    goodbye_door: false,
                    too_old: None,
                    regressed: false,
                },
            };
            if matches!(&out.result, Err(why) if why.contains(hub::NOT_SPACE_MEMBER)) {
                if !on_disk.contains(share) {
                    remove_empty_space_db(paths, team, share);
                }
                continue;
            }
            if out.regressed {
                regressed.push(share.hex());
            }
            if out.too_old.is_some() {
                report.update_needed = out.too_old;
            }
            report.per_space.push((*share, out.result));
        }
    }
    report.rollback = (!regressed.is_empty()).then_some(RollbackNotice { domains: regressed });
    finish(paths, team, now, previous, report, goodbye_stub)
}

/// Takes back the empty database a refused first round of a space left behind (never one that held data:
/// the caller only passes spaces that were not on disk before this round).
fn remove_empty_space_db(paths: &ProfilePaths, team: &TeamId, share: &ShareId) {
    let base = domain::team_dir(paths, team).join(format!("share-{}.db", share.hex()));
    for suffix in ["", "-wal", "-shm"] {
        let mut p = base.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// Signs the Q8 self-add when this device is eligible for this (already read) space; true when an op was
/// appended. A failure is logged and leaves the round as it was.
fn self_add_pending(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    roster_store: &LauncherStore,
    share: &LauncherStore,
) -> bool {
    let me = id.public().device_id();
    match roster::share_self_add_eligible(roster_store, share, &me) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            eprintln!("sshub: self-add not checked: {e:#}");
            return false;
        }
    }
    match crate::team::recovery::self_add_spaces(paths, id, team, &me) {
        Ok(added) => added,
        Err(e) => {
            eprintln!("sshub: could not add this device to the space: {e:#}");
            false
        }
    }
}

fn skip_all(report: &mut TeamRoundReport, spaces: &[ShareId], why: &str) {
    report.roster = Err(why.to_string());
    skip_spaces(report, spaces, why);
}

fn skip_spaces(report: &mut TeamRoundReport, spaces: &[ShareId], why: &str) {
    report.per_space = spaces.iter().map(|s| (*s, Err(why.to_string()))).collect();
}

fn finish(
    paths: &ProfilePaths,
    team: &TeamId,
    now: i64,
    previous: Option<Stored>,
    report: TeamRoundReport,
    goodbye_stub: Option<String>,
) -> Result<TeamRoundReport> {
    let ok = report.roster.is_ok() && report.per_space.iter().all(|(_, r)| r.is_ok());
    let unreachable_since = (!report.hub_reachable).then(|| {
        previous
            .as_ref()
            .filter(|p| !p.last.hub_reachable)
            .and_then(|p| p.unreachable_since)
            .unwrap_or(now)
    });
    let stored = Stored {
        last: LastRound {
            at: now,
            ok,
            hub_reachable: report.hub_reachable,
            update_needed: report.update_needed,
        },
        unreachable_since,
        rollback: report.rollback.as_ref().map(|r| r.domains.clone()),
        // A verified goodbye stays: a removed device does not become a member again.
        goodbye: goodbye_stub.or(previous.and_then(|p| p.goodbye)),
    };
    let path = last_path(paths, team);
    std::fs::create_dir_all(path.parent().context("team dir")?)?;
    write_private(&path, &serde_json::to_vec(&stored)?)?;
    Ok(report)
}

// ---- status inputs ---------------------------------------------------------------------------

pub struct TeamStatusInputs {
    pub verdict: Verdict,
    /// Since when the Hub has been unreachable (verdict `HubUnreachable` only).
    pub since: Option<i64>,
    pub rollback: Option<RollbackNotice>,
    /// A verified goodbye stub, for the removed line.
    pub goodbye: Option<String>,
}

/// Removed beats update needed beats unreachable; no round yet counts as up to date.
pub(crate) fn verdict_of(stored: Option<&Stored>, removed: bool) -> (Verdict, Option<i64>) {
    if removed || stored.is_some_and(|s| s.goodbye.is_some()) {
        return (Verdict::Removed, None);
    }
    match stored {
        Some(s) if s.last.update_needed.is_some() => (Verdict::UpdateNeeded, None),
        Some(s) if !s.last.hub_reachable => (
            Verdict::HubUnreachable,
            Some(s.unreachable_since.unwrap_or(s.last.at)),
        ),
        _ => (Verdict::UpToDate, None),
    }
}

pub fn status_inputs(paths: &ProfilePaths, team: &TeamId) -> Result<TeamStatusInputs> {
    let secrets = crate::credentials::open_for_profile(paths);
    let me = domain::identity(paths, secrets.as_ref(), team)?
        .public()
        .device_id();
    status_inputs_for(paths, team, &me)
}

pub(crate) fn status_inputs_for(
    paths: &ProfilePaths,
    team: &TeamId,
    me: &DeviceId,
) -> Result<TeamStatusInputs> {
    let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
    let removed = roster::members(&roster_store)?
        .iter()
        .any(|m| m.device == *me && matches!(m.state, roster::MemberState::Cut));
    let stored = read_stored(paths, team)?;
    let (verdict, since) = verdict_of(stored.as_ref(), removed);
    Ok(TeamStatusInputs {
        verdict,
        since,
        rollback: stored
            .as_ref()
            .and_then(|s| s.rollback.clone())
            .map(|domains| RollbackNotice { domains }),
        goodbye: stored.and_then(|s| s.goodbye),
    })
}

// ---- background ------------------------------------------------------------------------------

/// Owns the background thread; dropping it stops the thread and waits for it.
pub struct TeamSyncHandle {
    stop: Option<mpsc::Sender<()>>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for TeamSyncHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        drop(self.stop.take()); // wakes the thread out of its wait
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One thread; each pass runs one round per team (roster, then its spaces), one after another.
pub fn spawn_background(paths: ProfilePaths) -> TeamSyncHandle {
    spawn_with(paths, BACKGROUND_PERIOD, |paths, team, cancel| {
        // The outcome is in last_round.json; a background pass has nowhere to print.
        let _ = round_cancellable(paths, team, cancel);
    })
}

pub(crate) fn spawn_with(
    paths: ProfilePaths,
    period: Duration,
    run: impl Fn(&ProfilePaths, &TeamId, &Arc<AtomicBool>) + Send + 'static,
) -> TeamSyncHandle {
    let (stop, rx) = mpsc::channel::<()>();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let thread = thread::spawn(move || loop {
        for team in domain::teams(&paths).unwrap_or_default() {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            run(&paths, &team, &flag);
        }
        match rx.recv_timeout(period) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    });
    TeamSyncHandle {
        stop: Some(stop),
        cancel,
        thread: Some(thread),
    }
}

// ---- `sync-now --team` -----------------------------------------------------------------------

/// A team by 16 hex characters or by its exact name.
pub fn resolve_team(paths: &ProfilePaths, query: &str) -> Result<TeamId> {
    if let Ok(id) = DomainId::parse(query) {
        return Ok(id);
    }
    let mut hits = Vec::new();
    for team in domain::teams(paths)? {
        let store = domain::open(paths, &team, &team, DomainKind::Roster)?;
        if roster::policy(&store)?.name == query {
            hits.push(team);
        }
    }
    match hits.as_slice() {
        [one] => Ok(*one),
        [] => bail!("no team is called '{query}'"),
        _ => bail!("'{query}' names more than one team; give its 16 hex characters"),
    }
}

/// `sync-now --team <t>`: one round, one row per domain, in the shape of the ring rows.
pub fn sync_now_team(paths: &ProfilePaths, query: &str, json_out: bool) -> Result<i32> {
    let team = resolve_team(paths, query)?;
    let report = round(paths, &team)?;
    let store = domain::open(paths, &team, &team, DomainKind::Roster)?;
    let names = roster::spaces(&store)?;
    let mut rows: Vec<(String, String, &Result<RoundSummary, String>)> =
        vec![("roster".into(), "roster".into(), &report.roster)];
    for (share, result) in &report.per_space {
        let name = names
            .iter()
            .find(|s| s.share == *share)
            .map_or_else(|| share.hex(), |s| s.name.clone());
        rows.push((share.hex(), name, result));
    }
    let mut array = Vec::new();
    let mut failed = false;
    let mut fork = false;
    for (space, name, result) in rows {
        match result {
            Ok(s) => {
                fork |= !s.forks.is_empty();
                if !json_out {
                    println!(
                        "{name}: ok applied {}, pending {}, received {}, sent {}",
                        s.applied, s.pending_arrived, s.received, s.sent
                    );
                }
                array.push(json!({
                    "team": team.hex(), "space": space, "name": name,
                    "status": if s.forks.is_empty() { "ok" } else { "fork" },
                    "applied": s.applied, "pending": s.pending_arrived,
                    "received": s.received, "sent": s.sent,
                    "rejected": s.rejected, "duplicates": s.duplicates,
                    "forks": s.forks, "behind": s.behind, "suspect": s.suspect,
                }));
            }
            Err(why) => {
                failed = true;
                if !json_out {
                    println!("{name}: offline/failed: {why}");
                }
                array.push(json!({
                    "team": team.hex(), "space": space, "name": name,
                    "status": "failed", "error": why,
                }));
            }
        }
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&array)?);
    }
    Ok(if fork {
        3
    } else if failed {
        1
    } else {
        0
    })
}
