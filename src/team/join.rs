//! Joining a team through the Hub's mailbox (design 4.6), plan 3.8b `join_request`, `pending_joins`,
//! `join_approve`.
//!
//! Frame order (JSON, `"t"` tagged, `JoinMsg`). J = joiner, A = admin, the Hub relay copies frames and
//! hands the turn over after each frame unless it carries `"more": true` (see `relay.rs`):
//! ```text
//! J  hello {name}                      cached by the relay and replayed to the admin that attaches
//! A  commit                            A commits to its reveal first (responder), J second (initiator)
//! J  commit
//! A  reveal
//! J  reveal (more)  confirm            J's confirm: ok, screen bit, signature over the transcript
//! A  ... typed words and label ...     (not on the wire: the admin types what J's screen shows)
//! A  confirm (more) roster (more)+ baseline    only after the words matched and the ops are built
//! J  done {ok}                         after J verified the roster chain from the invite's genesis
//! either side may send bye {reason} at any point and the session ends
//! ```
//! Commitments, reveals, the transcript and the confirm signatures are `enroll_core`'s. The words are
//! `sas_words(BLAKE3("sshub/team/join/v1" || team || invite || hub_fp || transcript_hash))`, so a join
//! cannot be replayed into another team, invite or Hub. No SAS downgrade: both `screen` bits must be true.
//! The admin gets three tries to type the words and the invite label; a parked session survives a typo.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sshub_sync_proto::enroll_core::{
    check_reveal, terminal_confirm_message, transcript_hash, Confirm, Party, Reveal, INITIATOR,
    RESPONDER,
};
use sshub_sync_proto::team::{
    Approver, DomainId, HistoryMode, InviteId, MemberId, Role, ShareId, ShareMember, TeamId, TeamOp,
};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::sync::crypto::{chain_hash, sas_words, verify, DeviceIdentity, DevicePublic};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::OpBody;
use crate::sync::protocol::SyncLink;
use crate::sync::wire::SignedOpBytes;
use crate::team::bootstrap::{self, recv_first_msg, recv_msg, send_msg, WireOp};
use crate::team::invite::{self, InviteLink};
use crate::team::relay::{join_limits, JOIN_WAIT_SECS};
use crate::team::{agent, domain, roster};

/// Typing tries per parked session.
pub(crate) const ATTEMPTS: u32 = 3;
/// Said to a joiner whose three tries are used up.
pub(crate) const TOO_MANY_TRIES: &str = "too many wrong tries: nothing was approved";
/// How long `pending_joins` waits for one invite's slot to answer.
const HELLO_WAIT: Duration = Duration::from_secs(20);
const OPS_PER_FRAME: usize = 100;
const MAX_ROSTER_OPS: usize = 30_000;

fn ser_hex<S: serde::Serializer>(d: &DomainId, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(&d.hex())
}

#[derive(Clone, Debug, Serialize)]
pub struct PendingJoin {
    #[serde(serialize_with = "ser_hex")]
    pub invite: InviteId,
    pub label: String,
    /// Untrusted text from the joiner's device: shown beside the label, never believed.
    pub joiner_name: String,
    pub at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ApprovedJoin {
    #[serde(serialize_with = "ser_hex")]
    pub member: MemberId,
    pub device: String,
}

#[derive(Clone, Debug)]
pub enum JoinOutcome {
    Joined {
        team: TeamId,
        spaces: Vec<(ShareId, String, u32)>,
    },
    Refused(String),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct BaselineSpace {
    pub share: String,
    pub hosts: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum JoinMsg {
    Hello {
        name: String,
        /// How many admin sessions of this joiner ended without an approval so far (a fresh admin
        /// process cannot know: three tries in all, plan 3.14).
        #[serde(default, skip_serializing_if = "is_zero")]
        tries: u32,
    },
    /// Hub to joiner: the admin went away before the join was done; start over (a new `Hello` follows).
    Retry,
    Commit {
        #[serde(with = "sshub_sync_proto::serde_hex::hex32")]
        commit: [u8; 32],
    },
    Reveal {
        reveal: Reveal,
        #[serde(default, skip_serializing_if = "is_false")]
        more: bool,
    },
    Confirm {
        confirm: Confirm,
        #[serde(default, skip_serializing_if = "is_false")]
        more: bool,
    },
    Roster {
        ops: Vec<WireOp>,
        more: bool,
    },
    Baseline {
        spaces: Vec<BaselineSpace>,
    },
    Done {
        ok: bool,
    },
    Bye {
        reason: String,
    },
}

/// The four words both screens show for this join.
pub(crate) fn join_words(
    team: &TeamId,
    invite: &InviteId,
    hub_fp: &[u8; 32],
    th: &[u8; 32],
) -> String {
    let mut m = b"sshub/team/join/v1".to_vec();
    m.extend_from_slice(&team.0);
    m.extend_from_slice(&invite.0);
    m.extend_from_slice(hub_fp);
    m.extend_from_slice(th);
    sas_words(&chain_hash(&m))
}

/// What a person typed, compared as words: case, spaces and hyphens do not matter.
pub(crate) fn normalize_words(s: &str) -> String {
    s.split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("-")
}

/// Said by whichever side finds the other's screen bit false (design 4.6: no SAS downgrade).
pub(crate) const NO_SCREEN: &str =
    "Can't join: the other computer did not confirm that its screen was checked";

/// This process's own screen bit: always true, except under the e2e hook `SSHUB_E2E_JOIN_SCREEN=0`.
pub(crate) fn own_screen() -> bool {
    #[cfg(feature = "e2e-hooks")]
    if std::env::var("SSHUB_E2E_JOIN_SCREEN").as_deref() == Ok("0") {
        return false;
    }
    true
}

/// Why `join_approve` refused; the Display text is the reason (the CLI prefixes `Can't approve: `).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinError {
    Expired,
    WrongWords { left: u32 },
    NobodyWaiting,
    AlreadyUsed,
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinError::Expired => write!(f, "the invite has expired"),
            JoinError::WrongWords { left } => {
                write!(f, "the words do not match ({left} attempts left)")
            }
            JoinError::NobodyWaiting => write!(f, "no one is waiting on this invite"),
            JoinError::AlreadyUsed => write!(f, "this invite was already used"),
        }
    }
}

impl std::error::Error for JoinError {}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control)
}

// ---- joiner side ----

pub(crate) struct JoinerCtx<'a> {
    pub link: &'a InviteLink,
    pub id: &'a DeviceIdentity,
    pub name: &'a str,
    /// A human reads the words on this device (always true outside tests).
    pub screen: bool,
}

pub(crate) struct Received {
    pub admin: DevicePublic,
    pub ops: Vec<WireOp>,
    pub baseline: Vec<BaselineSpace>,
}

/// The joiner's end of the session. `finish` verifies and stores what the admin sent; its error aborts.
pub(crate) fn joiner_session<L: SyncLink>(
    l: &mut L,
    cx: &JoinerCtx<'_>,
    on_words: &mut dyn FnMut(&str),
    finish: &mut dyn FnMut(Received) -> Result<JoinOutcome>,
) -> Result<JoinOutcome> {
    // Admin sessions of this joiner that ended without an approval (the Hub says `retry`): three tries in all.
    let mut tries = 0u32;
    'session: loop {
        macro_rules! next {
            ($pat:pat => $out:expr) => {
                match recv_msg::<_, JoinMsg>(l)? {
                    $pat => $out,
                    JoinMsg::Retry => {
                        tries += 1;
                        if tries >= ATTEMPTS {
                            return Ok(JoinOutcome::Refused(TOO_MANY_TRIES.into()));
                        }
                        continue 'session;
                    }
                    JoinMsg::Bye { reason } => return Ok(JoinOutcome::Refused(reason)),
                    _ => bail!("unexpected frame from the admin"),
                }
            };
        }
        send_msg(
            l,
            &JoinMsg::Hello {
                name: cx.name.to_string(),
                tries,
            },
        )?;
        let a_commit = next!(JoinMsg::Commit { commit } => commit);
        let me = Party::new(cx.id, cx.name, cx.screen);
        send_msg(
            l,
            &JoinMsg::Commit {
                commit: me.commit(INITIATOR),
            },
        )?;
        let a = next!(JoinMsg::Reveal { reveal, .. } => reveal);
        check_reveal(RESPONDER, &a_commit, &a)?;
        ensure!(
            a.ed25519_pub != me.reveal.ed25519_pub,
            "the admin presents this device's own key"
        );
        let th = transcript_hash(&me.reveal, &a);
        on_words(&join_words(
            &cx.link.team,
            &cx.link.invite,
            &cx.link.hub_fp,
            &th,
        ));
        send_msg(
            l,
            &JoinMsg::Reveal {
                reveal: me.reveal.clone(),
                more: true,
            },
        )?;
        let sig = cx
            .id
            .sign(&terminal_confirm_message(INITIATOR, true, &th, cx.screen));
        send_msg(
            l,
            &JoinMsg::Confirm {
                confirm: Confirm {
                    ok: true,
                    screen: cx.screen,
                    sig,
                },
                more: false,
            },
        )?;
        // The admin's answer comes after a person typed the words.
        let c = next!(JoinMsg::Confirm { confirm, .. } => confirm);
        ensure!(
            verify(
                &a.ed25519_pub,
                &terminal_confirm_message(RESPONDER, c.ok, &th, c.screen),
                &c.sig
            ),
            "bad confirmation signature"
        );
        if !c.ok {
            return Ok(JoinOutcome::Refused(
                "The admin did not accept the words.".into(),
            ));
        }
        if !(c.screen && cx.screen) {
            return Ok(JoinOutcome::Refused(NO_SCREEN.into()));
        }
        let mut ops = Vec::new();
        let baseline = loop {
            match recv_msg::<_, JoinMsg>(l)? {
                JoinMsg::Roster { ops: o, .. } => {
                    ops.extend(o);
                    ensure!(ops.len() <= MAX_ROSTER_OPS, "the roster is too large");
                }
                JoinMsg::Baseline { spaces } => break spaces,
                JoinMsg::Bye { reason } => return Ok(JoinOutcome::Refused(reason)),
                _ => bail!("unexpected frame from the admin"),
            }
        };
        return match finish(Received {
            admin: a.public(),
            ops,
            baseline,
        }) {
            Ok(out) => {
                send_msg(l, &JoinMsg::Done { ok: true })?;
                Ok(out)
            }
            Err(e) => {
                let _ = send_msg(l, &JoinMsg::Done { ok: false });
                Err(e)
            }
        };
    }
}

/// The joiner's verification: the history must start at the invite's genesis, contain the approval by an
/// admin the link allows, and name the Hub the link pinned.
pub(crate) fn finish_join(
    paths: &ProfilePaths,
    link: &InviteLink,
    me: &DevicePublic,
    r: Received,
) -> Result<JoinOutcome> {
    let team = link.team;
    let roster_db = domain::open(paths, &team, &team, DomainKind::Roster)?;
    let ops = bootstrap::from_wire(&r.ops)?;
    ensure!(
        ops.iter()
            .any(|o| bootstrap::is_team_create(o) && o.hash() == link.genesis),
        "the team's history does not start from the genesis in the invite link"
    );
    bootstrap::ingest_ordered(&roster_db, ops)?;
    let members = roster::members(&roster_db)?;
    let active = |dev: &str| {
        members
            .iter()
            .find(|m| m.device == dev && matches!(m.state, roster::MemberState::Active))
    };
    ensure!(
        active(&me.device_id()).is_some(),
        "the admin's approval is not in the team's history"
    );
    let admin_id = r.admin.device_id();
    let admin_ok = active(&admin_id).is_some_and(|m| matches!(m.role, Role::Admin | Role::Owner))
        && match &link.approver {
            Approver::Any => true,
            Approver::Device(d) => *d == admin_id,
        };
    ensure!(
        admin_ok,
        "the device that approved you is not an admin this invite allows"
    );
    let hub = roster::hub(&roster_db)?;
    ensure!(
        hub.ssh_fp == link.hub_fp && hub.relay == link.hub_device,
        "the team's Hub does not match the invite link"
    );
    let known = roster::spaces(&roster_db)?;
    let mut spaces = Vec::new();
    for b in r.baseline {
        let share = DomainId::parse(&b.share).map_err(|e| anyhow!("space id: {e}"))?;
        let row = known
            .iter()
            .find(|s| s.share == share)
            .context("the admin named a space the team does not have")?;
        domain::open_share(paths, &team, &share, &roster_db)?;
        spaces.push((share, row.name.clone(), b.hosts));
    }
    Ok(JoinOutcome::Joined { team, spaces })
}

/// True when this computer's roster database for `team` holds at least one op.
fn holds_roster_ops(paths: &ProfilePaths, team: &TeamId) -> bool {
    domain::open(paths, team, team, DomainKind::Roster)
        .and_then(|s| s.sync_chain_heads())
        .is_ok_and(|heads| !heads.is_empty())
}

/// `team join <link>`: pins the Hub key, dials the invite door, shows the words through `on_words`,
/// waits for an admin. On anything but success no team directory or key is left behind.
pub fn join_request(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    link: &InviteLink,
    on_words: &mut dyn FnMut(&str),
) -> Result<JoinOutcome> {
    let team = link.team;
    let dir = domain::team_dir(paths, &team);
    // A directory with no roster history is what an earlier join left when it was killed or refused
    // before approval (a key, a pinned host key, at most an empty database): it is no team, take it back.
    // One that holds roster ops is a team (or a join that got far enough to need `team forget`).
    if dir.exists() && !holds_roster_ops(paths, &team) {
        let _ = std::fs::remove_dir_all(&dir);
        let _ = store.delete(&format!("team-key:{}", team.hex()));
    }
    ensure!(
        !dir.exists(),
        "Can't join: this computer already has that team, or an earlier join of it was left half done. Run sshub team forget {}",
        team.hex()
    );
    let res = (|| -> Result<JoinOutcome> {
        let id = domain::identity(paths, store, &team)?;
        let known_hosts = dir.join("known_hosts");
        bootstrap::pin_hub_host_key(&link.hub, &link.hub_fp, &known_hosts)?;
        let invite_key = agent::identity_from_seed(&link.ssh_seed);
        let name = crate::sync::runtime::device_name();
        let cx = JoinerCtx {
            link,
            id: &id,
            name: &name,
            screen: own_screen(),
        };
        let me = id.public();
        let cancel = Arc::new(AtomicBool::new(false));
        agent::with_key(&invite_key, |env| {
            let argv = agent::hardened_argv(
                &link.hub,
                env,
                &known_hosts,
                &format!("join {}", link.invite.hex()),
            );
            agent::run_ssh(argv, &cancel, join_limits(), |conn| {
                joiner_session(conn, &cx, on_words, &mut |r| {
                    finish_join(paths, link, &me, r)
                })
            })
            .map_err(|e| anyhow!("{}", bootstrap::hub_unreachable(&link.hub, &e)))
        })
    })();
    match res {
        Ok(j @ JoinOutcome::Joined { .. }) => Ok(j),
        other => {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = store.delete(&format!("team-key:{}", team.hex()));
            other
        }
    }
}

// ---- admin side ----

pub(crate) enum Reply {
    WrongWords { left: u32 },
    Done(std::result::Result<ApprovedJoin, String>),
}

pub(crate) struct Decision {
    pub label: String,
    pub typed: String,
}

/// The channels between a parked admin session and the person typing.
pub(crate) struct Gate {
    pub hello: Sender<String>,
    pub decision: Receiver<Decision>,
    pub reply: Sender<Reply>,
}

pub(crate) struct Approval {
    pub approved: ApprovedJoin,
    pub ops: Vec<SignedOpBytes>,
    pub spaces: Vec<BaselineSpace>,
}

pub(crate) struct AdminCtx<'a> {
    pub team: TeamId,
    pub invite: &'a roster::InviteRow,
    pub hub_fp: [u8; 32],
    pub id: &'a DeviceIdentity,
    /// A person sits at this screen (always true outside tests).
    pub screen: bool,
}

/// The admin's end: runs the commit-reveal, parks until a person typed the words and the label (three
/// tries), then builds the approval through `approve`, sends the roster and the baseline.
pub(crate) fn admin_session<L: SyncLink>(
    l: &mut L,
    cx: &AdminCtx<'_>,
    gate: &Gate,
    wait: Duration,
    approve: &mut dyn FnMut(&DevicePublic, &str) -> Result<Approval>,
) -> Result<ApprovedJoin> {
    let r = admin_inner(l, cx, gate, wait, approve);
    if let Err(e) = &r {
        let _ = send_msg(
            l,
            &JoinMsg::Bye {
                reason: e.to_string(),
            },
        );
        let _ = gate.reply.send(Reply::Done(Err(e.to_string())));
    }
    r
}

fn admin_inner<L: SyncLink>(
    l: &mut L,
    cx: &AdminCtx<'_>,
    gate: &Gate,
    wait: Duration,
    approve: &mut dyn FnMut(&DevicePublic, &str) -> Result<Approval>,
) -> Result<ApprovedJoin> {
    let (hello_name, tried) = match recv_first_msg::<_, JoinMsg>(l)? {
        JoinMsg::Hello { name, tries } => (name, tries),
        JoinMsg::Bye { reason } => bail!("{reason}"),
        _ => bail!("the joiner did not start with a hello"),
    };
    ensure!(
        name_ok(&hello_name),
        "the joiner's device name is not acceptable"
    );
    let _ = gate.hello.send(hello_name.clone());
    let me = Party::new(cx.id, "admin", cx.screen);
    send_msg(
        l,
        &JoinMsg::Commit {
            commit: me.commit(RESPONDER),
        },
    )?;
    let j_commit = match recv_msg::<_, JoinMsg>(l)? {
        JoinMsg::Commit { commit } => commit,
        JoinMsg::Bye { reason } => bail!("the joiner left: {reason}"),
        _ => bail!("unexpected frame from the joiner"),
    };
    send_msg(
        l,
        &JoinMsg::Reveal {
            reveal: me.reveal.clone(),
            more: false,
        },
    )?;
    let j = match recv_msg::<_, JoinMsg>(l)? {
        JoinMsg::Reveal { reveal, .. } => reveal,
        JoinMsg::Bye { reason } => bail!("the joiner left: {reason}"),
        _ => bail!("unexpected frame from the joiner"),
    };
    check_reveal(INITIATOR, &j_commit, &j)?;
    ensure!(
        j.name == hello_name,
        "the joiner's name changed during the join"
    );
    ensure!(
        j.ed25519_pub != me.reveal.ed25519_pub,
        "the joiner presents the admin's own key"
    );
    let th = transcript_hash(&j, &me.reveal);
    let jc = match recv_msg::<_, JoinMsg>(l)? {
        JoinMsg::Confirm { confirm, .. } => confirm,
        JoinMsg::Bye { reason } => bail!("the joiner left: {reason}"),
        _ => bail!("unexpected frame from the joiner"),
    };
    ensure!(
        verify(
            &j.ed25519_pub,
            &terminal_confirm_message(INITIATOR, jc.ok, &th, jc.screen),
            &jc.sig
        ),
        "bad confirmation signature from the joiner"
    );
    ensure!(jc.ok, "the joiner did not confirm");
    if !jc.screen {
        bail!("{NO_SCREEN}");
    }
    if !cx.screen {
        // Only the e2e hook gets here: tell the joiner, who aborts, and approve nothing.
        let sig = cx
            .id
            .sign(&terminal_confirm_message(RESPONDER, true, &th, false));
        send_msg(
            l,
            &JoinMsg::Confirm {
                confirm: Confirm {
                    ok: true,
                    screen: false,
                    sig,
                },
                more: false,
            },
        )?;
        bail!("{NO_SCREEN}");
    }
    let words = join_words(&cx.team, &cx.invite.invite, &cx.hub_fp, &th);
    // Earlier admin sessions of this joiner used up some of the three tries.
    let mut left = ATTEMPTS.saturating_sub(tried);
    ensure!(left > 0, "{TOO_MANY_TRIES}");
    let label = loop {
        let d = gate
            .decision
            .recv_timeout(wait)
            .map_err(|_| anyhow!("nobody typed the words in time"))?;
        if d.label.trim().eq_ignore_ascii_case(cx.invite.label.trim())
            && normalize_words(&d.typed) == words
        {
            break d.label.trim().to_string();
        }
        left -= 1;
        let _ = gate.reply.send(Reply::WrongWords { left });
        ensure!(left > 0, "{TOO_MANY_TRIES}");
    };
    let ap = approve(&j.public(), &label)?;
    let sig = cx
        .id
        .sign(&terminal_confirm_message(RESPONDER, true, &th, cx.screen));
    send_msg(
        l,
        &JoinMsg::Confirm {
            confirm: Confirm {
                ok: true,
                screen: cx.screen,
                sig,
            },
            more: true,
        },
    )?;
    let wire = bootstrap::to_wire(&ap.ops);
    for chunk in wire.chunks(OPS_PER_FRAME) {
        send_msg(
            l,
            &JoinMsg::Roster {
                ops: chunk.to_vec(),
                more: true,
            },
        )?;
    }
    send_msg(
        l,
        &JoinMsg::Baseline {
            spaces: ap.spaces.clone(),
        },
    )?;
    match recv_msg::<_, JoinMsg>(l)? {
        JoinMsg::Done { ok: true } => {}
        JoinMsg::Done { ok: false } => bail!("the joiner could not verify the team history"),
        _ => bail!("unexpected frame from the joiner"),
    }
    let _ = gate.reply.send(Reply::Done(Ok(ap.approved.clone())));
    Ok(ap.approved)
}

/// The ops of an approval, appended with `id` (an admin of the roster): a `MemberAdd`, or for an
/// add-device invite a `MemberDeviceAdd`, plus a `ShareMemberAdd` in every space the new device joins.
pub(crate) fn approve_member(
    paths: &ProfilePaths,
    id: &DeviceIdentity,
    team: &TeamId,
    inv: &roster::InviteRow,
    joiner: &DevicePublic,
    name: &str,
) -> Result<Approval> {
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let me = id.public().device_id();
    ensure!(
        matches!(
            roster::role_of(&roster_db, &me)?,
            Some(Role::Admin | Role::Owner)
        ),
        "only an admin can approve a join"
    );
    ensure!(
        roster::invite(&roster_db, &inv.invite)?
            .is_some_and(|r| invite::live(&r, crate::store::now_ts())),
        "this invite was already used, revoked or has expired"
    );
    let basis = invite::signer_basis(&roster_db, &me)?;
    let (member, role, body): (MemberId, Role, TeamOp) = match inv.for_member {
        Some(m) => {
            let role = roster::members(&roster_db)?
                .into_iter()
                .find(|r| r.member == m && matches!(r.state, roster::MemberState::Active))
                .map(|r| r.role)
                .context("the member this device is for is not active")?;
            (
                m,
                role,
                TeamOp::MemberDeviceAdd {
                    member: m,
                    device: joiner.clone(),
                    name: name.to_string(),
                    via_recovery: false,
                    basis,
                },
            )
        }
        None => {
            let m = bootstrap::member_id_of(team, &joiner.ed25519_pub);
            (
                m,
                inv.role,
                TeamOp::MemberAdd {
                    member: m,
                    device: joiner.clone(),
                    name: name.to_string(),
                    role: inv.role,
                    invite: Some(inv.invite),
                    spaces: inv.spaces.clone(),
                    basis,
                },
            )
        }
    };
    roster::append(&roster_db, id, OpBody::Team(body))?;
    let shares: Vec<ShareId> = match inv.for_member {
        None => inv.spaces.clone(),
        Some(m) => {
            let mut v = Vec::new();
            for s in roster::spaces(&roster_db)? {
                let sdb = domain::open_share(paths, team, &s.share, &roster_db)?;
                if roster::space_members(&sdb)?.iter().any(|r| r.member == m) {
                    v.push(s.share);
                }
            }
            v
        }
    };
    let mut spaces = Vec::new();
    for share in shares {
        let sdb = domain::open_share(paths, team, &share, &roster_db)?;
        let share_basis = invite::signer_basis(&sdb, &me)?;
        roster::append(
            &sdb,
            id,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share,
                members: vec![ShareMember {
                    member,
                    device: joiner.clone(),
                    name: name.to_string(),
                    role,
                    invite: Some(inv.invite),
                }],
                history: HistoryMode::Full,
                baseline: sdb.sync_state_hash()?,
                rotate: None,
                pending_rewrap: vec![],
                history_links: vec![],
                grants: vec![],
                basis: share_basis,
            }),
        )?;
        spaces.push(BaselineSpace {
            share: share.hex(),
            hosts: u32::try_from(sdb.list_hosts()?.len())?,
        });
    }
    let ops = bootstrap::roster_ops(&roster_db)?
        .iter()
        .map(|o| (o.canonical_bytes(), o.signature))
        .collect();
    Ok(Approval {
        approved: ApprovedJoin {
            member,
            device: joiner.device_id(),
        },
        ops,
        spaces,
    })
}

struct Parked {
    name: String,
    tx: Sender<Decision>,
    rx: Receiver<Reply>,
}

type ParkedMap = Mutex<HashMap<(TeamId, InviteId), Parked>>;
static PARKED: LazyLock<ParkedMap> = LazyLock::new(Default::default);

fn parked() -> &'static ParkedMap {
    &PARKED
}

/// Registers a session for `(team, invite)` that `join_approve` can talk to; returns the session's ends.
pub(crate) fn park_gate(team: &TeamId, invite: &InviteId) -> (Gate, Receiver<String>) {
    let (hello_tx, hello_rx) = channel();
    let (dec_tx, dec_rx) = channel();
    let (rep_tx, rep_rx) = channel();
    parked().lock().unwrap().insert(
        (*team, *invite),
        Parked {
            name: String::new(),
            tx: dec_tx,
            rx: rep_rx,
        },
    );
    (
        Gate {
            hello: hello_tx,
            decision: dec_rx,
            reply: rep_tx,
        },
        hello_rx,
    )
}

/// Open invites this device may approve and that have a joiner waiting. Each waiting joiner's session is
/// parked in this process (its SSH connection stays open) until `join_approve` or the wait runs out.
pub fn pending_joins(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<Vec<PendingJoin>> {
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let id = Arc::new(domain::identity(paths, store, team)?);
    let me = id.public().device_id();
    if !matches!(
        roster::role_of(&roster_db, &me)?,
        Some(Role::Admin | Role::Owner)
    ) {
        return Ok(Vec::new());
    }
    let now = crate::store::now_ts();
    let hub = roster::hub(&roster_db)?;
    let known_hosts = domain::team_dir(paths, team).join("known_hosts");
    let mut out = Vec::new();
    for row in roster::open_invites(&roster_db, now)? {
        // Expired by THIS clock is not skipped: the Hub keeps the joiner waiting by its own clock, and
        // `join_approve` then says `the invite has expired`; hiding the join here would turn that
        // into `no one is waiting`.
        if row.state != "open" || !invite::approvable_by(&row, &me) {
            continue;
        }
        let key = (*team, row.invite);
        if let Some(p) = parked().lock().unwrap().get(&key) {
            out.push(PendingJoin {
                invite: row.invite,
                label: row.label.clone(),
                joiner_name: p.name.clone(),
                at: now,
            });
            continue;
        }
        let (gate, hello_rx) = park_gate(team, &row.invite);
        let (paths2, id2, team2, addr, kh, fp) = (
            paths.clone(),
            id.clone(),
            *team,
            hub.address.clone(),
            known_hosts.clone(),
            hub.ssh_fp,
        );
        let (invite_id, label) = (row.invite, row.label.clone());
        std::thread::spawn(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            let res = agent::with_key(&id2, |env| {
                let argv =
                    agent::hardened_argv(&addr, env, &kh, &format!("join {}", invite_id.hex()));
                agent::run_ssh(argv, &cancel, join_limits(), |conn| {
                    let cx = AdminCtx {
                        team: team2,
                        invite: &row,
                        hub_fp: fp,
                        id: &id2,
                        screen: own_screen(),
                    };
                    admin_session(
                        conn,
                        &cx,
                        &gate,
                        Duration::from_secs(JOIN_WAIT_SECS),
                        &mut |j, n| {
                            let ap = approve_member(&paths2, &id2, &team2, &row, j, n)?;
                            // The Hub renders the joiner's line from its own copy of the roster.
                            invite::publish_roster(&paths2, &team2)?;
                            Ok(ap)
                        },
                    )
                })
                .map_err(|e| anyhow!("{}", bootstrap::hub_unreachable(&addr, &e)))
            });
            if let Err(e) = res {
                let _ = gate.reply.send(Reply::Done(Err(e.to_string())));
            }
        });
        match hello_rx.recv_timeout(HELLO_WAIT) {
            Ok(name) => {
                if let Some(p) = parked().lock().unwrap().get_mut(&key) {
                    p.name = name.clone();
                }
                out.push(PendingJoin {
                    invite: invite_id,
                    label,
                    joiner_name: name,
                    at: now,
                });
            }
            Err(_) => {
                parked().lock().unwrap().remove(&key);
            }
        }
    }
    Ok(out)
}

/// Approves the joiner parked on `invite` with the words and label a person typed. A wrong try leaves the
/// session parked (three tries in all); the right one appends the ops, pushes them and tells the joiner.
pub fn join_approve(
    paths: &ProfilePaths,
    _store: &dyn PasswordStore,
    team: &TeamId,
    invite: &InviteId,
    label: &str,
    typed_words: &str,
) -> Result<ApprovedJoin> {
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    match roster::invite(&roster_db, invite)? {
        None => return Err(JoinError::NobodyWaiting.into()),
        Some(r) if r.state == "used" || r.state == "revoked" => {
            return Err(JoinError::AlreadyUsed.into())
        }
        Some(r) if !invite::live(&r, crate::store::now_ts()) => {
            return Err(JoinError::Expired.into())
        }
        Some(_) => {}
    }
    let key = (*team, *invite);
    let p = parked()
        .lock()
        .unwrap()
        .remove(&key)
        .ok_or(JoinError::NobodyWaiting)?;
    if p.tx
        .send(Decision {
            label: label.to_string(),
            typed: typed_words.to_string(),
        })
        .is_err()
    {
        // The session ended before anybody typed (the joiner's screen check failed, the joiner left):
        // what it ended with is the answer, not `no one is waiting`.
        let mut last = None;
        while let Ok(Reply::Done(Err(e))) = p.rx.try_recv() {
            last = Some(e);
        }
        return match last {
            Some(e) => bail!("{e}"),
            None => Err(JoinError::NobodyWaiting.into()),
        };
    }
    match p.rx.recv_timeout(Duration::from_secs(2 * JOIN_WAIT_SECS)) {
        Ok(Reply::WrongWords { left }) => {
            // After the third miss the session is over and the slot is cleared: nothing to park.
            if left > 0 {
                parked().lock().unwrap().insert(key, p);
            }
            Err(JoinError::WrongWords { left }.into())
        }
        Ok(Reply::Done(Ok(a))) => Ok(a),
        Ok(Reply::Done(Err(e))) => bail!("{e}"),
        Err(_) => Err(JoinError::NobodyWaiting.into()),
    }
}
