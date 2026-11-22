//! Team Hub op set (SSHub #81 stage 1, `docs/host-sync-contract.md` 4n): the one `OpBody::Team` payload.
//! Wire form: [`super::canonical`]. Id derivations: [`super::ids`]. No state, no I/O.

use crate::crypto::DevicePublic;
use crate::oplog::DeviceId;
use crate::uid::Uid;

/// Wire format of the team op set. A build below a domain's `min_format` refuses its rounds.
/// e2e builds override it with `SSHUB_E2E_TEAM_FORMAT` (read by the terminal, not by this crate).
pub const TEAM_FORMAT: u16 = 1;

/// Exactly 8 bytes, written as 16 lowercase hex characters. [`DomainId::parse`] is the only
/// parser of a domain id before any path is built.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct DomainId(pub [u8; 8]);

impl DomainId {
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() != 16
            || !s
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("an id is exactly 16 lowercase hex characters".into());
        }
        let mut out = [0u8; 8];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
        }
        Ok(Self(out))
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// The team id equals the roster domain id.
pub type TeamId = DomainId;
pub type ShareId = DomainId;
pub type MemberId = DomainId;
pub type InviteId = DomainId;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Owner,
    Admin,
    Writer,
    Reader,
    Relay,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Admin => "admin",
            Role::Writer => "writer",
            Role::Reader => "reader",
            Role::Relay => "relay",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "owner" => Role::Owner,
            "admin" => Role::Admin,
            "writer" => Role::Writer,
            "reader" => Role::Reader,
            "relay" => Role::Relay,
            _ => return None,
        })
    }
}

/// An authority grant: the op that gave `device` its role, named by hash and device.
/// `chain_len` is stored per `(op, device)` by the authority state, never on the wire.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GrantRef {
    pub op: [u8; 32],
    pub device: DeviceId,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cut {
    pub device: DeviceId,
    pub last_seq: u64,
    pub last_hash: [u8; 32],
    /// Admin grant, only for admin targets.
    pub target_basis: Option<GrantRef>,
    /// Newest grant of the target the signer saw, any role.
    pub target_role_basis: GrantRef,
    pub last_seen_counter: u64,
    pub void_recovery: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Dev {
    pub member: MemberId,
    pub device: DevicePublic,
    pub name: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HubRef {
    pub address: String,
    pub ssh_fp: [u8; 32],
    pub generation: u64,
    pub prev: Option<[u8; 32]>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Approver {
    Any,
    Device(DeviceId),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    Solo,
    Small,
    Company,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Preset::Solo => "solo",
            Preset::Small => "small",
            Preset::Company => "company",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "solo" => Preset::Solo,
            "small" => Preset::Small,
            "company" => Preset::Company,
            _ => return None,
        })
    }
}

/// Stage 1 builds accept only `None`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredsMode {
    None,
    Sealed,
}

impl CredsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CredsMode::None => "none",
            CredsMode::Sealed => "sealed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => CredsMode::None,
            "sealed" => CredsMode::Sealed,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RotateCause {
    Genesis,
    Join,
    Removal,
    Routine,
}

impl RotateCause {
    pub fn as_str(self) -> &'static str {
        match self {
            RotateCause::Genesis => "genesis",
            RotateCause::Join => "join",
            RotateCause::Removal => "removal",
            RotateCause::Routine => "routine",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "genesis" => RotateCause::Genesis,
            "join" => RotateCause::Join,
            "removal" => RotateCause::Removal,
            "routine" => RotateCause::Routine,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HistoryMode {
    Full,
    FromJoin,
}

impl HistoryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            HistoryMode::Full => "full",
            HistoryMode::FromJoin => "from_join",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "full" => HistoryMode::Full,
            "from_join" => HistoryMode::FromJoin,
            _ => return None,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SeenHead {
    pub device: DeviceId,
    pub seq: u64,
    pub op: [u8; 32],
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Grant {
    pub device: DeviceId,
    pub wrapped: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HistoryLink {
    pub epoch: u64,
    pub wrapped: Vec<u8>,
}

/// Frozen now, produced from stage 2.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ShareKeyRotateBody {
    pub share: ShareId,
    pub key_epoch: u64,
    pub key_id: [u8; 32],
    pub prev_key_id: Option<[u8; 32]>,
    pub basis: GrantRef,
    /// At most 256.
    pub seen: Vec<SeenHead>,
    pub cause: RotateCause,
    pub cuts: Vec<Cut>,
    /// At most 200.
    pub recipients: Vec<DeviceId>,
    pub grants: Vec<Grant>,
    pub history_links: Vec<HistoryLink>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ShareMember {
    pub member: MemberId,
    pub device: DevicePublic,
    pub name: String,
    pub role: Role,
    pub invite: Option<InviteId>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RoleBoundary {
    pub device: DeviceId,
    pub effective_after_seq: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SeqSeen {
    pub device: DeviceId,
    pub seq: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Argon2Profile {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TeamOp {
    TeamCreate {
        team: TeamId,
        nonce: [u8; 16],
        name: String,
        preset: Preset,
        k: u8,
        min_format: u16,
        owner: Dev,
        relay: DevicePublic,
        hub: HubRef,
    },
    MemberAdd {
        member: MemberId,
        device: DevicePublic,
        name: String,
        role: Role,
        invite: Option<InviteId>,
        spaces: Vec<ShareId>,
        basis: GrantRef,
    },
    MemberRemove {
        member: MemberId,
        cuts: Vec<Cut>,
        basis: GrantRef,
    },
    MemberRoleSet {
        member: MemberId,
        role: Role,
        /// 1 to 8 entries.
        devices: Vec<RoleBoundary>,
        target_basis: Option<GrantRef>,
        target_role_basis: GrantRef,
        basis: GrantRef,
    },
    MemberDeviceAdd {
        member: MemberId,
        device: DevicePublic,
        name: String,
        via_recovery: bool,
        basis: GrantRef,
    },
    MemberRecoveryRegister {
        member: MemberId,
        recovery: DevicePublic,
        argon2: Argon2Profile,
        basis: GrantRef,
    },
    MemberRecoveryReplace {
        member: MemberId,
        recovery: Option<DevicePublic>,
        argon2: Option<Argon2Profile>,
        basis: GrantRef,
    },
    RecoveryReject {
        cut_hash: [u8; 32],
    },
    HostPin {
        host_uid: Uid,
        fp: [u8; 32],
    },
    ExposureAck {
        removal: [u8; 32],
        cred_ids: Vec<[u8; 32]>,
        reason: String,
        basis: GrantRef,
    },
    OwnerTransfer {
        new_owner: MemberId,
        basis: GrantRef,
    },
    OwnerTransferPropose {
        new_owner: MemberId,
        owner_seen: Vec<SeqSeen>,
        basis: GrantRef,
    },
    OwnerTransferConfirm {
        propose: [u8; 32],
        basis: GrantRef,
    },
    OwnerTransferCancel {
        propose: [u8; 32],
    },
    /// `for_member` `Some`: approval produces `MemberDeviceAdd`, not `MemberAdd` (team add-device).
    InviteCreate {
        invite: InviteId,
        approver: Approver,
        role: Role,
        spaces: Vec<ShareId>,
        for_member: Option<MemberId>,
        expiry: i64,
        ssh_pub: [u8; 32],
        label: String,
        basis: GrantRef,
    },
    InviteRevoke {
        invite: InviteId,
    },
    HubKey {
        hub: HubRef,
        relay: DevicePublic,
        basis: GrantRef,
    },
    /// Identical body in the roster log and as the share log's seq 1; in a share log `basis` is
    /// informational (plan 3.3).
    ShareCreate {
        share: ShareId,
        nonce: [u8; 16],
        name: String,
        creds: CredsMode,
        relay: DevicePublic,
        creator: Dev,
        basis: GrantRef,
    },
    /// Stage 1: always void ("creds later").
    ShareCredsEnable {
        share: ShareId,
        rotate: ShareKeyRotateBody,
        basis: GrantRef,
    },
    ShareMemberAdd {
        share: ShareId,
        /// 1 to 16 entries.
        members: Vec<ShareMember>,
        history: HistoryMode,
        baseline: [u8; 32],
        rotate: Option<ShareKeyRotateBody>,
        pending_rewrap: Vec<[u8; 32]>,
        history_links: Vec<HistoryLink>,
        grants: Vec<Grant>,
        basis: GrantRef,
    },
    ShareMemberRemove {
        share: ShareId,
        member: MemberId,
        cuts: Vec<Cut>,
        basis: GrantRef,
    },
    SpacePolicySet {
        share: ShareId,
        allow: Vec<String>,
        basis: GrantRef,
    },
    TeamPolicySet {
        min_format: Option<u16>,
        admin_cosign_k: Option<u8>,
        basis: GrantRef,
    },
}

impl TeamOp {
    /// Variant name, as it appears in the canonical body and in `sync_ops.kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            TeamOp::TeamCreate { .. } => "TeamCreate",
            TeamOp::MemberAdd { .. } => "MemberAdd",
            TeamOp::MemberRemove { .. } => "MemberRemove",
            TeamOp::MemberRoleSet { .. } => "MemberRoleSet",
            TeamOp::MemberDeviceAdd { .. } => "MemberDeviceAdd",
            TeamOp::MemberRecoveryRegister { .. } => "MemberRecoveryRegister",
            TeamOp::MemberRecoveryReplace { .. } => "MemberRecoveryReplace",
            TeamOp::RecoveryReject { .. } => "RecoveryReject",
            TeamOp::HostPin { .. } => "HostPin",
            TeamOp::ExposureAck { .. } => "ExposureAck",
            TeamOp::OwnerTransfer { .. } => "OwnerTransfer",
            TeamOp::OwnerTransferPropose { .. } => "OwnerTransferPropose",
            TeamOp::OwnerTransferConfirm { .. } => "OwnerTransferConfirm",
            TeamOp::OwnerTransferCancel { .. } => "OwnerTransferCancel",
            TeamOp::InviteCreate { .. } => "InviteCreate",
            TeamOp::InviteRevoke { .. } => "InviteRevoke",
            TeamOp::HubKey { .. } => "HubKey",
            TeamOp::ShareCreate { .. } => "ShareCreate",
            TeamOp::ShareCredsEnable { .. } => "ShareCredsEnable",
            TeamOp::ShareMemberAdd { .. } => "ShareMemberAdd",
            TeamOp::ShareMemberRemove { .. } => "ShareMemberRemove",
            TeamOp::SpacePolicySet { .. } => "SpacePolicySet",
            TeamOp::TeamPolicySet { .. } => "TeamPolicySet",
        }
    }
}
