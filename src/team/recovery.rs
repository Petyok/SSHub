// --- crypto (agent T2) ---
//! Recovery phrase: generation, the slow derivation of the recovery device, read-back positions.
//! The word list is the EFF large list already embedded for the Vault phrase.

use anyhow::{bail, Result};
use rand_core::{OsRng, RngCore};
use sshub_sync_proto::team::{MemberId, TeamId};
use zeroize::Zeroizing;

use crate::sync::crypto::{try_argon2_derive, Argon2Profile, DeviceIdentity, ARGON2_MASTER};

const EFF_LARGE: &str =
    include_str!("../../crates/sshub-sync-proto/assets/wordlists/eff_large.txt");
const PHRASE_WORDS: usize = 6;
const SALT_CONTEXT: &[u8] = b"sshub/team/recovery/v1";
const DEVICE_CONTEXT: &str = "sshub/team/recovery/device/v1";
/// Refusal threshold: the 1 GiB profile needs headroom.
const MIN_FREE_KIB: u64 = 2 * 1024 * 1024;

fn words() -> &'static [&'static str] {
    use std::sync::OnceLock;
    static LIST: OnceLock<Vec<&'static str>> = OnceLock::new();
    LIST.get_or_init(|| {
        let w: Vec<&str> = EFF_LARGE.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(w.len(), 7776, "EFF word list must hold exactly 7776 words");
        w
    })
}

/// Uniform in `0..n` (n <= u32::MAX) by rejection, so no modulo bias.
fn below(n: u32) -> u32 {
    let zone = u32::MAX - (u32::MAX % n);
    loop {
        let x = OsRng.next_u32();
        if x < zone {
            return x % n;
        }
    }
}

/// Six words, each drawn uniformly (with replacement) from the OS RNG: about 77 bits.
pub fn generate_phrase() -> Vec<String> {
    let list = words();
    (0..PHRASE_WORDS)
        .map(|_| list[below(list.len() as u32) as usize].to_string())
        .collect()
}

/// The Argon2id profile every recovery registration carries and every check compares against.
pub fn argon2_profile_const() -> Argon2Profile {
    ARGON2_MASTER
}

/// `MemAvailable` from `/proc/meminfo` in KiB; `None` when it cannot be read.
pub(crate) fn mem_available_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = s.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// The recovery device of `member` in `team`, rebuilt from the phrase alone.
pub fn derive(team: &TeamId, member: &MemberId, phrase: &[String]) -> Result<DeviceIdentity> {
    if phrase.len() != PHRASE_WORDS {
        bail!("A recovery phrase has exactly {PHRASE_WORDS} words.");
    }
    let list = words();
    for w in phrase {
        if *w != w.to_lowercase() || !list.contains(&w.as_str()) {
            bail!("\"{w}\" is not a word of the recovery word list. Check the spelling.");
        }
    }
    if mem_available_kib().is_some_and(|k| k < MIN_FREE_KIB) {
        bail!(
            "Not enough free memory to restore from the recovery phrase: close other programs and try again. It needs 2 GiB free."
        );
    }
    let mut h = blake3::Hasher::new();
    h.update(SALT_CONTEXT);
    h.update(&team.0);
    h.update(&member.0);
    let salt: [u8; 16] = h.finalize().as_bytes()[..16].try_into().expect("16 of 32");
    let password = Zeroizing::new(phrase.join(" "));
    let ikm = Zeroizing::new(try_argon2_derive(&password, &salt, argon2_profile_const())?);
    Ok(DeviceIdentity::from_seed(&ikm, DEVICE_CONTEXT))
}

/// Two distinct random positions in `0..6` to ask back after the phrase was shown.
pub fn read_back_words(_phrase: &[String]) -> [usize; 2] {
    let a = below(PHRASE_WORDS as u32) as usize;
    let b = (a + 1 + below(PHRASE_WORDS as u32 - 1) as usize) % PHRASE_WORDS;
    [a, b]
}

// --- rules and builders (lane A owner) ---

use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::{Argon2Profile as TeamArgon2, GrantRef, TeamOp};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::team::{domain, roster};

/// The profile as written into the op body (the rules check it against the fixed constant).
fn op_profile() -> TeamArgon2 {
    let p = argon2_profile_const();
    TeamArgon2 {
        m_kib: p.mem_kib,
        t: p.iters,
        p: 1,
    }
}

#[derive(Clone, Debug)]
pub struct RecoveryUse {
    pub new_device: DeviceId,
    pub new_phrase: Option<Vec<String>>,
    /// Why the restored device could not rejoin its member's spaces yet (the roster half is committed and the
    /// phrase is burned either way): `None` when it did, or when there was nothing to rejoin. The
    /// rejoin is not retried automatically; the caller shows the text.
    pub rejoin: Option<String>,
}

/// What `use_phrase_with` does beyond adding the new device.
#[derive(Clone, Debug, Default)]
pub struct UseOpts {
    /// Old devices of the member to cut (the stolen or lost ones), each at the head this store holds.
    pub cut: Vec<DeviceId>,
    /// The NEW phrase to register, generated and read back by the caller BEFORE this call (a phrase registered
    /// cannot be un-registered). `None`: the recovery device is cut and no phrase remains.
    pub new_phrase: Option<Vec<String>>,
}

fn grant_op(store: &LauncherStore, device: &DeviceId) -> Result<GrantRef> {
    store.with_conn(|c| roster::my_grant(c, device))
}

/// `team recovery new`: register the recovery device derived from `phrase`. Runs only when a phrase is given
/// (a skipped phrase registers nothing).
pub fn register(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    phrase: &[String],
) -> Result<Op> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let (member, _) = roster_db.with_conn(|c| roster::my_member_of(c, &me))?;
    let recovery = derive(team, &member, phrase)?;
    let basis = grant_op(&roster_db, &me)?;
    roster::append(
        &roster_db,
        &id,
        OpBody::Team(TeamOp::MemberRecoveryRegister {
            member,
            recovery: recovery.public(),
            argon2: op_profile(),
            basis,
        }),
    )
}

/// `team recovery use` with the defaults (no cuts, no new phrase: the recovery device is cut): add this machine
/// as a new device and burn the phrase. One transaction in effect: every op is judged before the first is signed.
pub fn use_phrase(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    phrase: &[String],
) -> Result<RecoveryUse> {
    use_phrase_with(paths, store, team, member, phrase, &UseOpts::default())
}

/// The use, then its delivery: the ops are signed by the recovery device and the machine that is being added is
/// not known to the Hub until they arrive, so ONE roster round runs with the recovery key (the only key the
/// Hub knows for this member's new device). Without it the burn, the cuts and the new device stay on this
/// machine and the phrase stays live everywhere else.
pub fn use_phrase_with(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    phrase: &[String],
    opts: &UseOpts,
) -> Result<RecoveryUse> {
    let (mut used, rec) = use_phrase_local(paths, store, team, member, phrase, opts)?;
    publish_use(paths, team, &rec)?;
    // A restored owner or admin device (no other admin existed) re-enters its member's spaces by itself (Q8); a
    // held writer waits for a space admin (`roster::space_device_add`).
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let restored = roster::members(&roster_db)?.iter().any(|m| {
        m.device == used.new_device
            && m.state == roster::MemberState::Active
            && matches!(
                m.role,
                sshub_sync_proto::team::Role::Owner | sshub_sync_proto::team::Role::Admin
            )
    });
    if restored {
        // the use itself succeeded (roster half committed, phrase burned): a failed rejoin is reported, not raised
        used.rejoin = rejoin_spaces(paths, store, team, &used.new_device)
            .err()
            .map(|e| format!("{e:#}"));
    }
    Ok(used)
}

/// The restored device signs, in every space its member administers, the one `ShareMemberAdd` that names only
/// itself (the authority accepts it because the roster lists the device as an active owner or admin device of a
/// member that is a space admin through another device), and delivers it: a round to read the space, the append,
/// a round to push it. Needs the Hub to admit the device for that one step (lane H, `share_self_add_eligible`).
fn rejoin_spaces(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    device: &DeviceId,
) -> Result<()> {
    use crate::team::client::{round_over, SshHub};
    let new = domain::identity(paths, store, team)?;
    let round = || -> Result<()> {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::team::agent::with_key(&new, |agent| {
            round_over(
                paths,
                team,
                &new,
                crate::store::now_ts(),
                &SshHub {
                    agent,
                    cancel: &cancel,
                },
            )
        })
        .map(|_| ())
    };
    // 1. read: the spaces' logs reach this machine
    round()?;
    let added = self_add_spaces(paths, &new, team, device)?;
    // 2. push
    if added {
        round()?;
    }
    Ok(())
}

/// One roster round as the recovery device: its ops (add, cuts, replace) reach the Hub.
fn publish_use(paths: &ProfilePaths, team: &TeamId, rec: &DeviceIdentity) -> Result<()> {
    use crate::team::client::{round_over, SshHub};
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let report = crate::team::agent::with_key(rec, |agent| {
        round_over(
            paths,
            team,
            rec,
            crate::store::now_ts(),
            &SshHub {
                agent,
                cancel: &cancel,
            },
        )
    })?;
    match report.roster {
        Ok(_) => Ok(()),
        Err(why) => bail!("the Hub did not take the recovery: {why}"),
    }
}

/// The signing half of `rejoin_spaces` (no network): the one self-signed `ShareMemberAdd` in every space the
/// member administers. True when at least one was appended.
pub(crate) fn self_add_spaces(
    paths: &ProfilePaths,
    new: &DeviceIdentity,
    team: &TeamId,
    device: &DeviceId,
) -> Result<bool> {
    use sshub_sync_proto::team::{HistoryMode, Role, ShareMember};
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let me = roster::members(&roster_db)?
        .into_iter()
        .find(|m| m.device == *device)
        .ok_or_else(|| anyhow::anyhow!("the recovered device is not in the roster"))?;
    let mut added = false;
    for sp in roster::spaces(&roster_db)? {
        let Ok(sdb) = domain::open_share(paths, team, &sp.share, &roster_db) else {
            continue;
        };
        if !roster::share_self_add_eligible(&roster_db, &sdb, device)? {
            continue;
        }
        let rows = roster::space_members(&sdb)?;
        let Some(other) = rows.iter().find(|r| {
            r.member == me.member && r.role == Role::Admin && r.state == roster::MemberState::Active
        }) else {
            continue;
        };
        let basis = crate::team::invite::signer_basis(&sdb, &other.device)?;
        roster::append(
            &sdb,
            new,
            OpBody::Team(TeamOp::ShareMemberAdd {
                share: sp.share,
                members: vec![ShareMember {
                    member: me.member,
                    device: new.public(),
                    name: me.name.clone(),
                    role: Role::Admin,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: sdb.sync_state_hash()?,
                rotate: None,
                pending_rewrap: Vec::new(),
                history_links: Vec::new(),
                grants: Vec::new(),
                basis,
            }),
        )?;
        added = true;
    }
    Ok(added)
}

/// The local half of the use: every op judged and appended on this machine, signed by the recovery device.
pub(crate) fn use_phrase_local(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    phrase: &[String],
    opts: &UseOpts,
) -> Result<(RecoveryUse, DeviceIdentity)> {
    let rec = derive(team, member, phrase)?;
    let rec_id = rec.public().device_id();
    let new = domain::identity(paths, store, team)?;
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    // the live registration of this recovery device
    let (reg_op, registrar): ([u8; 32], DeviceId) = roster_db.with_conn(|c| {
        use rusqlite::OptionalExtension;
        let r: Option<(Vec<u8>, String)> = c
            .query_row(
                "SELECT op_hash, registrar FROM team_recovery WHERE member_id = ?1 AND recovery_device = ?2 AND state = 'active'",
                rusqlite::params![&member.0[..], rec_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (h, reg) = r.ok_or_else(|| anyhow::anyhow!("this phrase is not registered for this member"))?;
        let h: [u8; 32] = h.try_into().map_err(|_| anyhow::anyhow!("stored hash length"))?;
        Ok((h, reg))
    })?;
    let registrar_grant = grant_op(&roster_db, &registrar)?;
    let rec_grant = GrantRef {
        op: reg_op,
        device: rec_id.clone(),
    };
    // 1. the new device, as a junior device of the member
    roster::append(
        &roster_db,
        &rec,
        OpBody::Team(TeamOp::MemberDeviceAdd {
            member: *member,
            device: new.public(),
            name: "recovered device".to_string(),
            via_recovery: true,
            basis: registrar_grant,
        }),
    )?;
    // 2. the cuts the user asked for (each judged before it is signed)
    for d in &opts.cut {
        let cut = roster::build_cut(&roster_db, &rec, d, false)?;
        roster::append(
            &roster_db,
            &rec,
            OpBody::Team(TeamOp::MemberRemove {
                member: *member,
                cuts: vec![cut],
                basis: rec_grant.clone(),
            }),
        )?;
    }
    // 3. burn the phrase: replace it, or cut the recovery device
    let new_phrase = opts.new_phrase.clone();
    let replacement = match &new_phrase {
        Some(p) => Some(derive(team, member, p)?),
        None => None,
    };
    roster::append(
        &roster_db,
        &rec,
        OpBody::Team(TeamOp::MemberRecoveryReplace {
            member: *member,
            recovery: replacement.as_ref().map(|r| r.public()),
            argon2: replacement.as_ref().map(|_| op_profile()),
            basis: rec_grant,
        }),
    )?;
    Ok((
        RecoveryUse {
            new_device: new.public().device_id(),
            new_phrase,
            rejoin: None,
        },
        rec,
    ))
}

/// `team recovery replace`: a device of the member replaces the recovery phrase (`None`: remove it).
pub fn replace(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    new_phrase: Option<&[String]>,
) -> Result<Op> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let (member, _) = roster_db.with_conn(|c| roster::my_member_of(c, &me))?;
    let basis: GrantRef = roster_db.with_conn(|c| {
        use rusqlite::OptionalExtension;
        let r: Option<(Vec<u8>, String)> = c
            .query_row(
                "SELECT op_hash, recovery_device FROM team_recovery WHERE member_id = ?1 AND state = 'active'",
                [&member.0[..]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (h, dev) = r.ok_or_else(|| anyhow::anyhow!("no recovery phrase is registered"))?;
        Ok(GrantRef { op: h.try_into().map_err(|_| anyhow::anyhow!("stored hash length"))?, device: dev })
    })?;
    let replacement = match new_phrase {
        Some(p) => Some(derive(team, &member, p)?),
        None => None,
    };
    roster::append(
        &roster_db,
        &id,
        OpBody::Team(TeamOp::MemberRecoveryReplace {
            member,
            recovery: replacement.as_ref().map(|r| r.public()),
            argon2: replacement.as_ref().map(|_| op_profile()),
            basis,
        }),
    )
}

/// A valid cut of THIS device signed by a recovery device, as `team status` shows it ("This device was cut by a
/// recovery on <date>") until the device vetoes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryCut {
    /// The cut op (`RecoveryReject { cut_hash }` names it).
    pub op: [u8; 32],
    /// The recovery device that signed the cut.
    pub by: DeviceId,
    /// The cut op's own timestamp.
    pub at: i64,
}

/// `(cut op, signed by a recovery device)` for every applied cut naming a device, and the cut ops it answered.
type CutsNaming = (Vec<(RecoveryCut, bool)>, Vec<[u8; 32]>);

/// Every applied cut op that names `device`, with whether its signer is a recovery device, and the cut ops this
/// device already answered with a `RecoveryReject`.
fn cuts_naming(roster_db: &LauncherStore, device: &DeviceId) -> Result<CutsNaming> {
    roster_db.with_conn(|c| {
        let ops = |kind: &str, only_applied: bool| -> Result<Vec<([u8; 32], Op)>> {
            let sql = if only_applied {
                "SELECT op_hash, canonical, signature FROM sync_ops WHERE kind = ?1 AND state IN ('applied','approved')"
            } else {
                "SELECT op_hash, canonical, signature FROM sync_ops WHERE kind = ?1"
            };
            let mut s = c.prepare(sql)?;
            let rows = s
                .query_map([kind], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::new();
            for (h, canonical, sig) in rows {
                let (Ok(h), Ok(sig)) = (<[u8; 32]>::try_from(h), <[u8; 64]>::try_from(sig)) else {
                    continue;
                };
                if let Ok(op) = Op::from_canonical(&canonical, sig) {
                    out.push((h, op));
                }
            }
            Ok(out)
        };
        let answered: Vec<[u8; 32]> = ops("RecoveryReject", false)?
            .into_iter()
            .filter(|(_, o)| o.device_id == *device)
            .filter_map(|(_, o)| match o.body {
                OpBody::Team(TeamOp::RecoveryReject { cut_hash }) => Some(cut_hash),
                _ => None,
            })
            .collect();
        let mut out = Vec::new();
        for (hash, op) in ops("MemberRemove", true)? {
            let OpBody::Team(TeamOp::MemberRemove { cuts, .. }) = &op.body else {
                continue;
            };
            if !cuts.iter().any(|x| x.device == *device) {
                continue;
            }
            let by_recovery: bool = c
                .query_row(
                    "SELECT COALESCE(MAX(is_recovery), 0) FROM team_members WHERE device_id = ?1",
                    [&op.device_id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            out.push((
                RecoveryCut {
                    op: hash,
                    by: op.device_id.clone(),
                    at: op.timestamp,
                },
                by_recovery,
            ));
        }
        Ok((out, answered))
    })
}

/// The recovery-signed cuts of `device` that no `RecoveryReject` of its own answers yet. Read from the roster, so a
/// cut that is void (a veto arrived, a registrar was cut) is not listed.
pub fn recovery_cuts_of(roster_db: &LauncherStore, device: &DeviceId) -> Result<Vec<RecoveryCut>> {
    let (cuts, answered) = cuts_naming(roster_db, device)?;
    Ok(cuts
        .into_iter()
        .filter(|(c, by_recovery)| *by_recovery && !answered.contains(&c.op))
        .map(|(c, _)| c)
        .collect())
}

/// True when `device` is cut and EVERY cut that names it is signed by a recovery device: the one case in which the
/// Hub lets it connect to the roster domain, to push its `RecoveryReject` (design 4.3 3b). A cut by an admin, a
/// device cutting itself or a member leaving is final: false.
pub fn cut_only_by_recovery(roster_db: &LauncherStore, device: &DeviceId) -> Result<bool> {
    let (cuts, _) = cuts_naming(roster_db, device)?;
    Ok(!cuts.is_empty() && cuts.iter().all(|(_, by_recovery)| *by_recovery))
}

/// `team recovery reject`: this device vetoes every recovery-signed cut of itself with a `RecoveryReject` (design
/// 4.3 3b). Explicit, never automatic: a found-again laptop must not silently undo its owner's recovery. The op's
/// seq is above the cut's `last_seq` because it is the next op of this chain; the authority function then voids
/// the cut. Returns the ops appended (none: nothing to reject).
pub fn reject_cuts(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<Vec<Op>> {
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let mut out = Vec::new();
    for cut in recovery_cuts_of(&roster_db, &me)? {
        out.push(roster::append(
            &roster_db,
            &id,
            OpBody::Team(TeamOp::RecoveryReject { cut_hash: cut.op }),
        )?);
    }
    Ok(out)
}
