//! Id derivations of the team op set (plan 3.2): BLAKE3 of a domain-separated preimage, first 8
//! bytes unless noted. A device id is the 8 decoded bytes of its 16 hex characters wherever it
//! enters a preimage.

use super::ops::{DomainId, MemberId, ShareId, TeamId};
use crate::oplog::DeviceId;
use crate::uid::Uid;

const TEAM_CTX: &[u8] = b"sshub/team/id/v1";
const SHARE_CTX: &[u8] = b"sshub/team/share/v1";
const MEMBER_CTX: &[u8] = b"sshub/team/member/v1";
const UID_CTX: &[u8] = b"sshub/team/uid/v1";

fn h8(parts: &[&[u8]]) -> [u8; 8] {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 8];
    out.copy_from_slice(&h.finalize().as_bytes()[..8]);
    out
}

/// `team = H("sshub/team/id/v1" || owner.ed25519_pub || nonce)`; equals the roster domain id.
pub fn team_id(owner_ed25519: &[u8; 32], nonce: &[u8; 16]) -> TeamId {
    DomainId(h8(&[TEAM_CTX, owner_ed25519, nonce]))
}

/// `share = H("sshub/team/share/v1" || team || nonce)`. A share id equal to the team id, or one
/// already used, is void: that check belongs to the authority state, which knows the used ids.
pub fn share_id(team: &TeamId, nonce: &[u8; 16]) -> ShareId {
    DomainId(h8(&[SHARE_CTX, &team.0, nonce]))
}

/// `member = H("sshub/team/member/v1" || team || first_device_ed25519_pub)`.
pub fn member_id(team: &TeamId, first_device_ed25519: &[u8; 32]) -> MemberId {
    DomainId(h8(&[MEMBER_CTX, &team.0, first_device_ed25519]))
}

fn device_bytes(device: &DeviceId) -> Result<[u8; 8], String> {
    Ok(DomainId::parse(device)?.0)
}

/// `uid_tag(dev) = H("sshub/team/uid/v1" || dev_id_bytes)`.
pub fn uid_tag(device: &DeviceId) -> Result<[u8; 8], String> {
    Ok(h8(&[UID_CTX, &device_bytes(device)?]))
}

/// Creator-derived uid of a host, group or identity created by `device` in its op `seq`:
/// `uid_tag(device) || H("sshub/team/uid/v1" || device_id_bytes || seq_u64_be)` (16 bytes).
pub fn creator_uid(device: &DeviceId, seq: u64) -> Result<Uid, String> {
    let id = device_bytes(device)?;
    let mut uid = [0u8; 16];
    uid[..8].copy_from_slice(&h8(&[UID_CTX, &id]));
    uid[8..].copy_from_slice(&h8(&[UID_CTX, &id, &seq.to_be_bytes()]));
    Ok(uid)
}

/// Whether `uid` is exactly the uid `device` derives for its op `seq`.
pub fn uid_derives_from(uid: &Uid, device: &DeviceId, seq: u64) -> bool {
    creator_uid(device, seq).is_ok_and(|u| &u == uid)
}

/// Whether the tag half of `uid` names `device` (the creator of a uid is the device whose tag
/// matches and which authored an op at the matching seq).
pub fn uid_tag_matches(uid: &Uid, device: &DeviceId) -> bool {
    uid_tag(device).is_ok_and(|t| t == uid[..8])
}
