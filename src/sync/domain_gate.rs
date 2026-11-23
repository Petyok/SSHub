//! The allow table of a log domain (SSHub #81 stage 1, plan 3.2): which op bodies each kind of
//! database accepts. One exhaustive `match` per level with no wildcard arm, so a new `OpBody` or
//! `TeamOp` variant fails to compile until someone classifies it (default-deny by construction).

use anyhow::{bail, Result};
use rusqlite::{Connection, OptionalExtension};
use sshub_sync_proto::team::{DomainId, TeamOp};

use super::oplog::OpBody;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DomainKind {
    /// The personal ring (#13): no `domain` in the op bytes.
    Personal,
    /// A team's roster log.
    Roster,
    /// One space of a team.
    Share,
}

impl DomainKind {
    /// The `sync_meta` `domain_kind` value of a team database.
    pub fn meta_str(self) -> Option<&'static str> {
        match self {
            DomainKind::Personal => None,
            DomainKind::Roster => Some("roster"),
            DomainKind::Share => Some("share"),
        }
    }
}

/// May an op with this body be stored in a database of this kind?
pub fn allowed(kind: DomainKind, body: &OpBody) -> bool {
    use DomainKind::*;
    match body {
        // Content: personal ring and spaces, never the roster.
        OpBody::HostUpsert { .. }
        | OpBody::HostDelete { .. }
        | OpBody::GroupUpsert { .. }
        | OpBody::GroupDelete { .. }
        | OpBody::IdentityUpsert { .. }
        | OpBody::IdentityDelete { .. } => kind != Roster,
        // Everything else #13 has: the personal ring only.
        OpBody::CredUpdate { .. }
        | OpBody::DeviceAdd { .. }
        | OpBody::DeviceRevoke { .. }
        | OpBody::ShareRelease { .. }
        | OpBody::ShareGrant { .. }
        | OpBody::ShareReshareSession { .. }
        | OpBody::ShareStorageKey { .. }
        | OpBody::ShareReshareBatch { .. }
        | OpBody::ShareReshareConfirmBatch { .. }
        | OpBody::WrapKeyRotate { .. }
        | OpBody::CertIssue { .. }
        | OpBody::CertRevoke { .. }
        | OpBody::CertHostOpened { .. }
        | OpBody::PhoneReenroll { .. }
        | OpBody::PhoneReenrollCancel { .. }
        | OpBody::RecoveryApprove { .. }
        | OpBody::RecoveryAck { .. }
        | OpBody::ModeChange { .. }
        | OpBody::HeadAttest { .. }
        | OpBody::RedApprove { .. }
        | OpBody::RedPhoneSign { .. }
        | OpBody::RedFactor { .. }
        | OpBody::FactorRegister { .. }
        | OpBody::DeviceRoleChange { .. }
        | OpBody::ExemptionSet { .. }
        | OpBody::CertExtend { .. }
        | OpBody::CertRenew { .. }
        | OpBody::PhoneHandover { .. }
        | OpBody::BulkExport { .. }
        | OpBody::CheckpointPropose { .. }
        | OpBody::CheckpointSign { .. } => kind == Personal,
        OpBody::Team(t) => match t {
            TeamOp::TeamCreate { .. }
            | TeamOp::MemberAdd { .. }
            | TeamOp::MemberRemove { .. }
            | TeamOp::MemberDeviceAdd { .. }
            | TeamOp::MemberRecoveryRegister { .. }
            | TeamOp::MemberRecoveryReplace { .. }
            | TeamOp::RecoveryReject { .. }
            | TeamOp::OwnerTransfer { .. }
            | TeamOp::OwnerTransferPropose { .. }
            | TeamOp::OwnerTransferConfirm { .. }
            | TeamOp::OwnerTransferCancel { .. }
            | TeamOp::InviteCreate { .. }
            | TeamOp::InviteRevoke { .. }
            | TeamOp::TeamPolicySet { .. } => kind == Roster,
            TeamOp::ShareCreate { .. } | TeamOp::MemberRoleSet { .. } | TeamOp::HubKey { .. } => {
                kind == Roster || kind == Share
            }
            TeamOp::ShareCredsEnable { .. }
            | TeamOp::ShareMemberAdd { .. }
            | TeamOp::ShareMemberRemove { .. }
            | TeamOp::SpacePolicySet { .. }
            | TeamOp::HostPin { .. }
            | TeamOp::ExposureAck { .. } => kind == Share,
        },
    }
}

/// What this database is: `sync_meta` `domain` (hex16) and `domain_kind` (`roster` or `share`).
/// A database with neither key is the personal ring; one with only one of them is corrupt.
pub fn kind_of(conn: &Connection) -> Result<(DomainKind, Option<DomainId>)> {
    let get = |key: &str| -> Result<Option<String>> {
        let v: Option<Vec<u8>> = conn
            .query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        v.map(|b| String::from_utf8(b).map_err(|_| anyhow::anyhow!("sync_meta {key} is not text")))
            .transpose()
    };
    match (get("domain")?, get("domain_kind")?) {
        (None, None) => Ok((DomainKind::Personal, None)),
        (Some(d), Some(k)) => {
            let id = DomainId::parse(&d).map_err(|e| anyhow::anyhow!("sync_meta domain: {e}"))?;
            match k.as_str() {
                "roster" => Ok((DomainKind::Roster, Some(id))),
                "share" => Ok((DomainKind::Share, Some(id))),
                other => bail!("sync_meta domain_kind {other:?} is not roster or share"),
            }
        }
        _ => bail!("sync_meta holds only one of domain and domain_kind"),
    }
}

#[cfg(test)]
mod tests;
