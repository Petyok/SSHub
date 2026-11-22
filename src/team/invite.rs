//! Invites: the `InviteCreate` op, the link string, the 24 hour hygiene (plan 3.7, 3.8b, 3.10).
//!
//! An invite is a bearer door (the ephemeral SSH key in the link) plus a live human check (the typed words
//! of `join.rs`). Expiry is hygiene: the approver's clock decides at approval and the Hub omits expired lines.

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sshub_sync_proto::team::{
    Approver, DomainId, GrantRef, InviteId, MemberId, Role, ShareId, TeamId, TeamOp,
};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{Op, OpBody};
use crate::team::bootstrap::{hex_fixed, split_addr};
use crate::team::{agent, bootstrap, domain, roster};

/// An invite is valid for 24 hours from the approver's clock.
pub const INVITE_TTL_SECS: i64 = 24 * 3600;
const LINK_PREFIX: &str = "sshub-invite:1:";

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InviteLink {
    pub hub: String,
    pub hub_fp: [u8; 32],
    pub hub_device: String,
    pub genesis: [u8; 32],
    pub team: TeamId,
    pub approver: Approver,
    pub invite: InviteId,
    pub ssh_seed: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkJson {
    hub: String,
    hub_fp: String,
    hub_device: String,
    genesis: String,
    team: String,
    approver: String,
    invite: String,
    ssh_seed: String,
}

pub fn link_encode(l: &InviteLink) -> String {
    let j = LinkJson {
        hub: l.hub.clone(),
        hub_fp: hex::encode(l.hub_fp),
        hub_device: l.hub_device.clone(),
        genesis: hex::encode(l.genesis),
        team: l.team.hex(),
        approver: match &l.approver {
            Approver::Any => "any".into(),
            Approver::Device(d) => d.clone(),
        },
        invite: l.invite.hex(),
        ssh_seed: hex::encode(l.ssh_seed),
    };
    let body = serde_json::to_vec(&j).expect("plain strings serialise");
    format!("{LINK_PREFIX}{}", URL_SAFE_NO_PAD.encode(body))
}

pub fn link_parse(s: &str) -> Result<InviteLink> {
    let b64 = s
        .trim()
        .strip_prefix(LINK_PREFIX)
        .ok_or_else(|| anyhow!("not an invite link (it starts with {LINK_PREFIX})"))?;
    let raw = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|_| anyhow!("the invite link is damaged"))?;
    let j: LinkJson =
        serde_json::from_slice(&raw).map_err(|_| anyhow!("the invite link is damaged"))?;
    split_addr(&j.hub)?;
    DomainId::parse(&j.hub_device).map_err(|e| anyhow!("hub_device: {e}"))?;
    let approver = if j.approver == "any" {
        Approver::Any
    } else {
        DomainId::parse(&j.approver).map_err(|e| anyhow!("approver: {e}"))?;
        Approver::Device(j.approver)
    };
    let l = InviteLink {
        hub_fp: hex_fixed(&j.hub_fp, "hub_fp")?,
        genesis: hex_fixed(&j.genesis, "genesis")?,
        team: DomainId::parse(&j.team).map_err(|e| anyhow!("team: {e}"))?,
        invite: DomainId::parse(&j.invite).map_err(|e| anyhow!("invite: {e}"))?,
        ssh_seed: hex_fixed(&j.ssh_seed, "ssh_seed")?,
        hub: j.hub,
        hub_device: j.hub_device,
        approver,
    };
    ensure!(
        link_encode(&l) == s.trim(),
        "the invite link is not in canonical form"
    );
    Ok(l)
}

/// The grant under which `device` acts now: the op that gave it its current role epoch (`added_op` of
/// its newest active `team_members` row, table 3.9). Every admin-signed op names it as `basis`.
pub(crate) fn signer_basis(store: &LauncherStore, device: &str) -> Result<GrantRef> {
    let op: Option<Vec<u8>> = store.with_conn(|c| {
        Ok(c.query_row(
            "SELECT added_op FROM team_members WHERE device_id = ?1 AND state = 'active'
             ORDER BY from_seq DESC LIMIT 1",
            params![device],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    let op = op.with_context(|| format!("device {device} holds no active grant in this log"))?;
    Ok(GrantRef {
        op: op.try_into().map_err(|_| anyhow!("stored grant hash"))?,
        device: device.to_string(),
    })
}

/// An invite that can still be used at `now`.
pub(crate) fn live(row: &roster::InviteRow, now: i64) -> bool {
    row.state == "open" && row.expiry > now
}

/// Whether `device` may approve this invite (the invite's approver; its role is checked by the roster).
pub(crate) fn approvable_by(row: &roster::InviteRow, device: &str) -> bool {
    match &row.approver {
        Approver::Any => true,
        Approver::Device(d) => d == device,
    }
}

/// Pushes the roster (and every space) to the Hub: an invite or an approval means nothing until the Hub
/// has it, because its sshd lines are rendered from its copy.
pub(crate) fn publish_roster(paths: &ProfilePaths, team: &TeamId) -> Result<()> {
    let report = crate::team::client::round(paths, team)?;
    report
        .roster
        .map(|_| ())
        .map_err(|e| anyhow!("the Hub did not take the change: {e}"))
}

/// The op and the link of one invite, local only (no Hub traffic): tests and `invite_create` share it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn invite_create_local(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    label: &str,
    role: Role,
    spaces: &[ShareId],
    approver: Approver,
    for_member: Option<MemberId>,
    now: i64,
) -> Result<(InviteLink, Op)> {
    ensure!(
        !label.trim().is_empty()
            && label.chars().count() <= 64
            && !label.chars().any(char::is_control),
        "Can't invite: the label must be 1 to 64 characters without control characters"
    );
    ensure!(
        matches!(role, Role::Admin | Role::Writer | Role::Reader),
        "Can't invite: an invite gives admin, writer or reader, never owner or relay"
    );
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let id = domain::identity(paths, store, team)?;
    let me = id.public().device_id();
    if !matches!(
        roster::role_of(&roster_db, &me)?,
        Some(Role::Admin | Role::Owner)
    ) {
        bail!("Can't invite: only admins can invite. Ask an admin of the team");
    }
    let spaces: Vec<ShareId> = if spaces.is_empty() {
        roster::spaces(&roster_db)?
            .into_iter()
            .filter(|s| s.state != "void")
            .map(|s| s.share)
            .collect()
    } else {
        spaces.to_vec()
    };
    let hub = roster::hub(&roster_db)?;
    let mut invite = [0u8; 8];
    let mut seed = [0u8; 32];
    OsRng.fill_bytes(&mut invite);
    OsRng.fill_bytes(&mut seed);
    let invite = DomainId(invite);
    let basis = signer_basis(&roster_db, &me)?;
    let op = roster::append(
        &roster_db,
        &id,
        OpBody::Team(TeamOp::InviteCreate {
            invite,
            approver: approver.clone(),
            role,
            spaces,
            for_member,
            expiry: now + INVITE_TTL_SECS,
            ssh_pub: agent::identity_from_seed(&seed).public().ed25519_pub,
            label: label.to_string(),
            basis,
        }),
    )?;
    let link = InviteLink {
        hub: hub.address,
        hub_fp: hub.ssh_fp,
        hub_device: hub.relay,
        genesis: bootstrap::genesis_hash(&roster_db)?,
        team: *team,
        approver,
        invite,
        ssh_seed: seed,
    };
    Ok((link, op))
}

/// `team invite` / `team add-device`: appends the `InviteCreate`, gets it to the Hub, returns the link.
#[allow(clippy::too_many_arguments)]
pub fn invite_create(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    label: &str,
    role: Role,
    spaces: &[ShareId],
    approver: Approver,
    for_member: Option<MemberId>,
) -> Result<InviteLink> {
    let (link, _) = invite_create_local(
        paths,
        store,
        team,
        label,
        role,
        spaces,
        approver,
        for_member,
        crate::store::now_ts(),
    )?;
    publish_roster(paths, team)?;
    Ok(link)
}
