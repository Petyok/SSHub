//! `gate_table_matrix`: the expected table is written here from the plan (3.2) as name sets, apart from
//! the exhaustive `match` in `allowed`; every body variant must be a sample, so a new variant fails here
//! (and fails to compile there) until classified.

use std::collections::BTreeSet;

use super::*;
use crate::store::LauncherStore;
use crate::sync::crypto::DevicePublic;
use crate::sync::oplog::canonical::body_name;
use crate::sync::oplog::*;
use sshub_sync_proto::team::*;

fn dp() -> DevicePublic {
    DevicePublic {
        ed25519_pub: [1; 32],
        x25519_pub: [2; 32],
        mlkem_pub: vec![3],
    }
}

fn g() -> GrantRef {
    GrantRef {
        op: [1; 32],
        device: "0011223344556677".into(),
    }
}

fn id() -> DomainId {
    DomainId([7; 8])
}

fn cut() -> Cut {
    Cut {
        device: "0011223344556677".into(),
        last_seq: 1,
        last_hash: [0; 32],
        target_basis: None,
        target_role_basis: g(),
        last_seen_counter: 0,
        void_recovery: false,
    }
}

fn dev() -> Dev {
    Dev {
        member: id(),
        device: dp(),
        name: "d".into(),
    }
}

fn rotate() -> ShareKeyRotateBody {
    ShareKeyRotateBody {
        share: id(),
        key_epoch: 1,
        key_id: [0; 32],
        prev_key_id: None,
        basis: g(),
        seen: vec![],
        cause: RotateCause::Genesis,
        cuts: vec![],
        recipients: vec![],
        grants: vec![],
        history_links: vec![],
    }
}

fn hub() -> HubRef {
    HubRef {
        address: "h:1".into(),
        ssh_fp: [0; 32],
        generation: 1,
        prev: None,
    }
}

fn team_ops() -> Vec<TeamOp> {
    vec![
        TeamOp::TeamCreate {
            team: id(),
            nonce: [0; 16],
            name: "t".into(),
            preset: Preset::Solo,
            k: 1,
            min_format: 1,
            owner: dev(),
            relay: dp(),
            hub: hub(),
        },
        TeamOp::MemberAdd {
            member: id(),
            device: dp(),
            name: "m".into(),
            role: Role::Writer,
            invite: None,
            spaces: vec![],
            basis: g(),
        },
        TeamOp::MemberRemove {
            member: id(),
            cuts: vec![cut()],
            basis: g(),
        },
        TeamOp::MemberRoleSet {
            member: id(),
            role: Role::Reader,
            devices: vec![RoleBoundary {
                device: "0011223344556677".into(),
                effective_after_seq: 1,
            }],
            target_basis: None,
            target_role_basis: g(),
            basis: g(),
        },
        TeamOp::MemberDeviceAdd {
            member: id(),
            device: dp(),
            name: "m".into(),
            via_recovery: false,
            basis: g(),
        },
        TeamOp::MemberRecoveryRegister {
            member: id(),
            recovery: dp(),
            argon2: Argon2Profile {
                m_kib: 1,
                t: 1,
                p: 1,
            },
            basis: g(),
        },
        TeamOp::MemberRecoveryReplace {
            member: id(),
            recovery: None,
            argon2: None,
            basis: g(),
        },
        TeamOp::RecoveryReject { cut_hash: [0; 32] },
        TeamOp::HostPin {
            host_uid: [1; 16],
            fp: [0; 32],
        },
        TeamOp::ExposureAck {
            removal: [0; 32],
            cred_ids: vec![],
            reason: "r".into(),
            basis: g(),
        },
        TeamOp::OwnerTransfer {
            new_owner: id(),
            basis: g(),
        },
        TeamOp::OwnerTransferPropose {
            new_owner: id(),
            owner_seen: vec![],
            basis: g(),
        },
        TeamOp::OwnerTransferConfirm {
            propose: [0; 32],
            basis: g(),
        },
        TeamOp::OwnerTransferCancel { propose: [0; 32] },
        TeamOp::InviteCreate {
            invite: id(),
            approver: Approver::Any,
            role: Role::Writer,
            spaces: vec![],
            for_member: None,
            expiry: 1,
            ssh_pub: [0; 32],
            label: "l".into(),
            basis: g(),
        },
        TeamOp::InviteRevoke { invite: id() },
        TeamOp::HubKey {
            hub: hub(),
            relay: dp(),
            basis: g(),
        },
        TeamOp::ShareCreate {
            share: id(),
            nonce: [0; 16],
            name: "s".into(),
            creds: CredsMode::None,
            relay: dp(),
            creator: dev(),
            basis: g(),
        },
        TeamOp::ShareCredsEnable {
            share: id(),
            rotate: rotate(),
            basis: g(),
        },
        TeamOp::ShareMemberAdd {
            share: id(),
            members: vec![],
            history: HistoryMode::Full,
            baseline: [0; 32],
            rotate: None,
            pending_rewrap: vec![],
            history_links: vec![],
            grants: vec![],
            basis: g(),
        },
        TeamOp::ShareMemberRemove {
            share: id(),
            member: id(),
            cuts: vec![],
            basis: g(),
        },
        TeamOp::SpacePolicySet {
            share: id(),
            allow: vec![],
            basis: g(),
        },
        TeamOp::TeamPolicySet {
            min_format: None,
            admin_cosign_k: None,
            basis: g(),
        },
    ]
}

fn personal_ops() -> Vec<OpBody> {
    let d = || "0011223344556677".to_string();
    vec![
        OpBody::HostUpsert {
            host_uid: [1; 16],
            fields: HostFields::default(),
        },
        OpBody::HostDelete { host_uid: [1; 16] },
        OpBody::GroupUpsert {
            group_uid: [2; 16],
            fields: GroupFields::default(),
        },
        OpBody::GroupDelete { group_uid: [2; 16] },
        OpBody::IdentityUpsert {
            identity_uid: [3; 16],
            fields: IdentityFields::default(),
        },
        OpBody::IdentityDelete {
            identity_uid: [3; 16],
        },
        OpBody::CredUpdate {
            host_uid: [1; 16],
            ciphertext: vec![1],
            wrapped_shares: vec![],
        },
        OpBody::DeviceAdd {
            device: dp(),
            name: "n".into(),
            role: DeviceRole::Holder,
            attendance: Attendance::Attended,
            kind: DeviceKind::Terminal,
            verified_by: VerifiedBy::Sas,
        },
        OpBody::DeviceRevoke { device_id: d() },
        OpBody::ShareRelease {
            host_uid: [1; 16],
            request_id: 1,
            requester: d(),
            eph_x25519_pub: [0; 32],
        },
        OpBody::ShareGrant {
            host_uid: [1; 16],
            request_id: 1,
            requester: d(),
            epoch: 1,
            sealed: vec![],
        },
        OpBody::ShareReshareSession {
            epoch: 1,
            to: d(),
            sealed: vec![],
        },
        OpBody::ShareStorageKey {
            epoch: 1,
            sealed: vec![],
        },
        OpBody::ShareReshareBatch {
            epoch: 1,
            new_holders: vec![],
            items: vec![],
        },
        OpBody::ShareReshareConfirmBatch {
            epoch: 1,
            items: vec![],
        },
        OpBody::WrapKeyRotate {
            device_id: d(),
            wrap_epoch: 1,
            x25519_pub: [0; 32],
            mlkem_pub: vec![],
        },
        OpBody::CertIssue {
            device_id: d(),
            scope: CertScope::Hosts(vec![]),
            expiry: 1,
            max_new_hosts_per_day: 1,
            epoch_lo: 0,
            epoch_hi: 0,
        },
        OpBody::CertRevoke { cert_id: [0; 32] },
        OpBody::CertHostOpened {
            cert_id: [0; 32],
            host_uid: [1; 16],
        },
        OpBody::PhoneReenroll {
            initiated_at: 1,
            signers: vec![],
            via_paper: false,
            third_factor: ThirdFactor::Paper,
            liveness: vec![],
            paper_sig: None,
        },
        OpBody::PhoneReenrollCancel {
            reenroll_hash: [0; 32],
            by_phone: true,
            third_factor: None,
        },
        OpBody::RecoveryApprove {
            reenroll_hash: [0; 32],
        },
        OpBody::RecoveryAck {
            reenroll_hash: [0; 32],
            seen_at: 1,
        },
        OpBody::ModeChange {
            to: CredMode::Vault,
            migrated_on: d(),
            cosigner: None,
        },
        OpBody::HeadAttest {
            device_id: d(),
            seq: 1,
            chain_hash: [0; 32],
        },
        OpBody::RedApprove { op_hash: [0; 32] },
        OpBody::RedPhoneSign { op_hash: [0; 32] },
        OpBody::RedFactor {
            op_hash: [0; 32],
            factor: ThirdFactor::Paper,
            sig: [0; 64],
        },
        OpBody::FactorRegister {
            factor: ThirdFactor::Paper,
            public: [0; 32],
            sealed: vec![],
            salt: [0; 16],
            sender: None,
        },
        OpBody::DeviceRoleChange {
            device_id: d(),
            to: DeviceRole::Mirror,
        },
        OpBody::ExemptionSet {
            device_id: d(),
            slot: None,
        },
        OpBody::CertExtend {
            cert_id: [0; 32],
            extra_hosts: 1,
        },
        OpBody::CertRenew {
            cert_id: [0; 32],
            expiry: 1,
        },
        OpBody::PhoneHandover {
            new_phone: dp(),
            name: "p".into(),
        },
        OpBody::BulkExport {
            requester: d(),
            window_secs: 60,
        },
        OpBody::CheckpointPropose {
            cut: vec![],
            state_hash: [0; 32],
            state_len: 0,
            prev_checkpoint: [0; 32],
            required: vec![],
        },
        OpBody::CheckpointSign {
            proposal_hash: [0; 32],
        },
    ]
}

const CONTENT: [&str; 6] = [
    "HostUpsert",
    "HostDelete",
    "GroupUpsert",
    "GroupDelete",
    "IdentityUpsert",
    "IdentityDelete",
];
const ROSTER_ONLY: [&str; 14] = [
    "TeamCreate",
    "MemberAdd",
    "MemberRemove",
    "MemberDeviceAdd",
    "MemberRecoveryRegister",
    "MemberRecoveryReplace",
    "RecoveryReject",
    "OwnerTransfer",
    "OwnerTransferPropose",
    "OwnerTransferConfirm",
    "OwnerTransferCancel",
    "InviteCreate",
    "InviteRevoke",
    "TeamPolicySet",
];
const ROSTER_AND_SHARE: [&str; 3] = ["ShareCreate", "MemberRoleSet", "HubKey"];
const SHARE_ONLY: [&str; 6] = [
    "ShareCredsEnable",
    "ShareMemberAdd",
    "ShareMemberRemove",
    "SpacePolicySet",
    "HostPin",
    "ExposureAck",
];

fn name(b: &OpBody) -> &'static str {
    match b {
        OpBody::Team(t) => t.kind(),
        other => body_name(other),
    }
}

/// The plan's table: everything that is neither content nor a team op is personal-ring only.
fn expect(kind: DomainKind, n: &str) -> bool {
    let personal_only = !CONTENT.contains(&n)
        && !ROSTER_ONLY.contains(&n)
        && !ROSTER_AND_SHARE.contains(&n)
        && !SHARE_ONLY.contains(&n);
    match kind {
        DomainKind::Personal => CONTENT.contains(&n) || personal_only,
        DomainKind::Roster => ROSTER_ONLY.contains(&n) || ROSTER_AND_SHARE.contains(&n),
        DomainKind::Share => {
            CONTENT.contains(&n) || ROSTER_AND_SHARE.contains(&n) || SHARE_ONLY.contains(&n)
        }
    }
}

#[test]
fn gate_table_matrix() {
    let mut bodies = personal_ops();
    bodies.extend(team_ops().into_iter().map(OpBody::Team));
    let names: BTreeSet<_> = bodies.iter().map(name).collect();
    assert_eq!(bodies.len(), 37 + 23);
    assert_eq!(names.len(), 37 + 23, "one sample per variant");
    for n in CONTENT
        .iter()
        .chain(&ROSTER_ONLY)
        .chain(&ROSTER_AND_SHARE)
        .chain(&SHARE_ONLY)
    {
        assert!(names.contains(n), "{n} is not a sample");
    }
    let mut yes = [0usize; 3];
    for b in &bodies {
        for (i, kind) in [DomainKind::Personal, DomainKind::Roster, DomainKind::Share]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                allowed(kind, b),
                expect(kind, name(b)),
                "{:?} {}",
                kind,
                name(b)
            );
            yes[i] += usize::from(allowed(kind, b));
        }
    }
    // 37 personal bodies, 17 roster bodies (14 + 3), 6 content + 3 + 6 share bodies
    assert_eq!(yes, [37, 17, 15]);
    // no team body is ever allowed on the personal ring
    assert!(team_ops()
        .into_iter()
        .all(|t| !allowed(DomainKind::Personal, &OpBody::Team(t))));
}

#[test]
fn kind_of_reads_sync_meta_and_refuses_half_set_keys() {
    let store = LauncherStore::open_in_memory().unwrap();
    let put = |k: &str, v: &str| {
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
                    rusqlite::params![k, v.as_bytes()],
                )?;
                Ok(())
            })
            .unwrap()
    };
    let kind = || store.with_conn(kind_of);
    assert_eq!(kind().unwrap(), (DomainKind::Personal, None));
    put("domain", "0011223344556677");
    assert!(kind().is_err(), "domain without domain_kind is corrupt");
    put("domain_kind", "roster");
    let want = DomainId::parse("0011223344556677").unwrap();
    assert_eq!(kind().unwrap(), (DomainKind::Roster, Some(want)));
    put("domain_kind", "share");
    assert_eq!(kind().unwrap(), (DomainKind::Share, Some(want)));
    put("domain_kind", "personal");
    assert!(kind().is_err());
    put("domain_kind", "roster");
    put("domain", "../../etc");
    assert!(
        kind().is_err(),
        "a domain id is parsed before it is trusted"
    );
}

/// Plan 3.15 item 8: `sync_ops.kind` of a team op is the `TeamOp` variant name; the codec body key stays "Team".
#[test]
fn sync_ops_kind_is_the_variant_name() {
    use crate::sync::oplog::merge::{insert_op, State};
    let store = LauncherStore::open_in_memory().unwrap();
    let mut bodies = vec![OpBody::HostUpsert {
        host_uid: [1; 16],
        fields: HostFields::default(),
    }];
    bodies.extend(team_ops().into_iter().map(OpBody::Team));
    let mut want = Vec::new();
    for (i, body) in bodies.into_iter().enumerate() {
        want.push(name(&body));
        let op = Op {
            device_id: "0011223344556677".into(),
            seq: i as u64 + 1,
            lamport: i as u64 + 1,
            prev_hash: [0; 32],
            timestamp: 1,
            epoch: 0,
            domain: Some([7; 8]),
            alg: crate::sync::crypto::ALG_CURRENT,
            body,
            signature: [0; 64],
        };
        store
            .with_conn(|c| insert_op(c, &op, State::Pending, Some("team-unsettled"), false, 1))
            .unwrap();
    }
    let kinds: Vec<String> = store
        .with_conn(|c| {
            let mut st = c.prepare("SELECT kind FROM sync_ops ORDER BY seq")?;
            let rows = st.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(kinds, want);
    assert!(!kinds.iter().any(|k| k == "Team"));
    // the codec key is unchanged
    assert_eq!(body_name(&OpBody::Team(team_ops().remove(0))), "Team");
}
