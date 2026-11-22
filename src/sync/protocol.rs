//! The sync round: messages, caps and the two sides of one exchange.
//!
//! One round between two enrolled devices, server speaking first:
//!
//! ```text
//! S Hello          C Hello            versions, nonces, ephemeral keys
//! C Auth           S Auth             signatures over the transcript (possession of the device keys)
//! C Prove          S Prove            pair epoch + MAC under the pair key (the ratchet)
//! C Heads          S Heads            chain heads, self-signed heads, fork proofs
//! C WantTail.. End S Tail..           client pulls
//! S WantTail.. End C Tail..           server pulls
//! C Finish         S Finish           MAC over the whole transcript under the round key
//! C Ack                               server commits the ratchet step
//! ```
//!
//! Every frame is absorbed into one transcript in send order, so a modified, dropped, reordered or
//! injected frame makes the `Finish` MACs fail and nothing is committed. A peer that cannot prove
//! the pair epoch ends the round as `Behind` before any op moves.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{anyhow, bail, ensure, Result};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use x25519_dalek::{EphemeralSecret, PublicKey as XPublic};

use super::crypto::{verify, DeviceIdentity};
use super::domain_gate::DomainKind;
use super::limits::{CHECKPOINT_CHUNK_BYTES, MAX_FRAME_BYTES, MAX_OPS_PER_TAIL};
use super::oplog::{
    DeviceId, DeviceStatus, ForkEvidence, HeadVerdict, IngestOutcome, Op, SignedHead,
};
use super::ratchet::{
    epoch_mac, epoch_mac_verify, load_pair, pair_key_from_exchange, ratchet_epoch, round_nonce,
    save_pair, PairState, Transcript,
};
use crate::store::LauncherStore;
pub(crate) use sshub_sync_proto::serde_hex::{b64, hex32, hex64};
use sshub_sync_proto::team::DomainId;

pub const PROTO_MAX: u16 = 1;
pub const PROTO_MIN: u16 = 1;

/// Entries in one `Heads` message (devices in a ring are few; this is a ceiling, not a target).
pub const MAX_HEADS: usize = 256;
/// Signed third-party heads gossiped per round.
pub const MAX_GOSSIP_HEADS: usize = 64;
/// Fork proofs forwarded per round.
pub const MAX_FORK_PROOFS: usize = 16;
/// All the fork proofs of one `Heads` message together (a frame holds a mebibyte).
pub const MAX_FORK_BYTES: usize = 256 * 1024;
/// `WantTail` requests one side may make per pull phase.
pub const MAX_WANTS_PER_PHASE: usize = 1024;
/// Ops one round may deliver in total.
pub const MAX_OPS_PER_ROUND: usize = 200_000;
/// A `Tail` frame is cut to fit this many bytes, well under the frame cap.
const TAIL_FRAME_BUDGET: usize = MAX_FRAME_BYTES / 2;
const MAX_REASON_BYTES: usize = 200;

const CLIENT: u8 = 0;
const SERVER: u8 = 1;

pub(crate) mod hex16 {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8; 16], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
        let s = String::deserialize(d)?;
        hex::decode(&s)
            .map_err(D::Error::custom)?
            .try_into()
            .map_err(|_| D::Error::custom("expected 16 bytes"))
    }
}

mod opt_hex32 {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => s.serialize_str(&hex::encode(v)),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|s| {
                hex::decode(&s)
                    .map_err(D::Error::custom)?
                    .try_into()
                    .map_err(|_| D::Error::custom("expected 32 bytes"))
            })
            .transpose()
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct HeadRef {
    pub device_id: DeviceId,
    pub seq: u64,
    #[serde(with = "hex32")]
    pub hash: [u8; 32],
}

/// A self-signed head on the wire (`sshub/sync/head/v1`).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct WireHead {
    pub device_id: DeviceId,
    pub seq: u64,
    #[serde(with = "hex32")]
    pub hash: [u8; 32],
    #[serde(with = "hex64")]
    pub sig: [u8; 64],
}

impl From<&SignedHead> for WireHead {
    fn from(h: &SignedHead) -> Self {
        Self {
            device_id: h.device_id.clone(),
            seq: h.seq,
            hash: h.hash,
            sig: h.sig,
        }
    }
}

impl From<WireHead> for SignedHead {
    fn from(h: WireHead) -> Self {
        SignedHead {
            device_id: h.device_id,
            seq: h.seq,
            hash: h.hash,
            sig: h.sig,
        }
    }
}

/// An op as it travels: its canonical bytes (the exact signed text) and the signature.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct WireOp {
    #[serde(with = "b64")]
    pub canonical: Vec<u8>,
    #[serde(with = "hex64")]
    pub sig: [u8; 64],
}

impl WireOp {
    pub fn of(op: &Op) -> Self {
        Self {
            canonical: op.canonical_bytes(),
            sig: op.signature,
        }
    }

    /// Strict decode: the canonical form must re-encode byte for byte.
    pub fn decode(&self) -> Result<Op> {
        Op::from_canonical(&self.canonical, self.sig)
    }

    fn cost(&self) -> usize {
        self.canonical.len() * 4 / 3 + 200
    }
}

/// Evidence that a device equivocated, in a form the receiver verifies by itself.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireFork {
    Ops { a: WireOp, b: WireOp },
    OpAndHead { op: WireOp, head: WireHead },
    Heads { a: WireHead, b: WireHead },
}

impl WireFork {
    fn of(e: &ForkEvidence) -> Self {
        match e {
            ForkEvidence::Ops(a, b) => Self::Ops {
                a: WireOp::of(a),
                b: WireOp::of(b),
            },
            ForkEvidence::OpAndHead(op, h) => Self::OpAndHead {
                op: WireOp::of(op),
                head: h.into(),
            },
            ForkEvidence::Heads(a, b) => Self::Heads {
                a: a.into(),
                b: b.into(),
            },
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Hello {
    /// Highest protocol version spoken, and the lowest still accepted.
    pub proto: u16,
    pub min_proto: u16,
    pub device_id: DeviceId,
    #[serde(with = "hex32")]
    pub nonce: [u8; 32],
    /// Ephemeral X25519 public key of this round.
    #[serde(with = "hex32")]
    pub eph: [u8; 32],
    /// Hash of the newest checkpoint this device holds, if any.
    #[serde(default, with = "opt_hex32")]
    pub checkpoint: Option<[u8; 32]>,
    /// Team rounds only (plan 3.4): the domain this round is about, hex16. Absent on personal rounds;
    /// the fields are skipped when `None` so a personal Hello (and the auth transcript that absorbs it)
    /// is byte-identical to the one built before team domains existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Client: the team op format it speaks (`TEAM_FORMAT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_format: Option<u16>,
    /// Hub reply: the minimum format the roster it projects requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_min_format: Option<u16>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
pub struct HeadsMsg {
    pub heads: Vec<HeadRef>,
    /// The sender's own freshly signed head.
    #[serde(default)]
    pub own: Option<WireHead>,
    /// Self-signed heads of third devices the sender stored.
    #[serde(default)]
    pub gossip: Vec<WireHead>,
    #[serde(default)]
    pub forks: Vec<WireFork>,
}

/// One head a `TeamSeen` record vouches for: the device, its seq and the first 8 bytes of the op hash (hex16).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct SeenHeadRef {
    pub device: DeviceId,
    pub seq: u64,
    pub prefix: String,
}

/// A device's signed "I have seen these heads" record (plan 3.4); not an op.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct WireSeen {
    pub device: DeviceId,
    pub counter: u64,
    pub ts: i64,
    pub heads: Vec<SeenHeadRef>,
    #[serde(with = "hex64")]
    pub sig: [u8; 64],
}

/// The last `team_format` a device spoke to the Hub (plan 3.15 item 3).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct DeviceFormat {
    pub device: DeviceId,
    pub format: u16,
    pub at: i64,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SyncMsg {
    Hello(Hello),
    Auth {
        #[serde(with = "hex64")]
        sig: [u8; 64],
    },
    /// `epoch` is the sender's pair epoch with the receiver (`None`: no history yet).
    Prove {
        epoch: Option<u64>,
        #[serde(with = "hex32")]
        mac: [u8; 32],
    },
    Heads(HeadsMsg),
    WantTail {
        device_id: DeviceId,
        after_seq: u64,
    },
    Tail {
        device_id: DeviceId,
        ops: Vec<WireOp>,
    },
    /// The requested range lies below the sender's prune floor: fetch the checkpoint instead.
    Pruned {
        device_id: DeviceId,
        floor_seq: u64,
    },
    WantCheckpoint {
        #[serde(with = "hex32")]
        hash: [u8; 32],
        offset: u64,
    },
    CheckpointChunk {
        #[serde(with = "hex32")]
        hash: [u8; 32],
        offset: u64,
        total: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// Trust-session path: ask the holder on the other end for its share of `host_uid` at `epoch`,
    /// sealed to `eph`. Sent instead of `Heads`.
    ShareRequest {
        #[serde(with = "hex16")]
        host_uid: [u8; 16],
        request_id: u64,
        #[serde(with = "hex32")]
        eph: [u8; 32],
        epoch: u64,
    },
    ShareGranted {
        request_id: u64,
        #[serde(with = "b64")]
        sealed: Vec<u8>,
    },
    ShareDeferred {
        request_id: u64,
        reason: String,
    },
    /// Team rounds: the seen records, one frame each way. `formats` is filled by the Hub only when the
    /// asking device is an active admin, and is absent from the bytes when empty.
    TeamSeen {
        records: Vec<WireSeen>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        formats: Vec<DeviceFormat>,
    },
    EndWants,
    Finish {
        #[serde(with = "hex32")]
        mac: [u8; 32],
    },
    Ack {
        #[serde(with = "hex32")]
        mac: [u8; 32],
    },
    EnrollHello(super::enroll::EnrollHello),
    EnrollCommit {
        #[serde(with = "hex32")]
        commit: [u8; 32],
    },
    EnrollReveal(super::enroll::Reveal),
    EnrollConfirm(super::enroll::Confirm),
    /// A chunk of the join anchor (contract 3c): the inviter's state, sent after the confirmation.
    EnrollAnchor {
        offset: u64,
        total: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// The hash of the whole anchor, ending the transfer.
    EnrollAnchorDone {
        #[serde(with = "hex32")]
        hash: [u8; 32],
    },
    Bye {
        reason: String,
    },
}

impl SyncMsg {
    fn name(&self) -> &'static str {
        match self {
            Self::Hello(_) => "hello",
            Self::Auth { .. } => "auth",
            Self::Prove { .. } => "prove",
            Self::Heads(_) => "heads",
            Self::WantTail { .. } => "want_tail",
            Self::Tail { .. } => "tail",
            Self::Pruned { .. } => "pruned",
            Self::WantCheckpoint { .. } => "want_checkpoint",
            Self::CheckpointChunk { .. } => "checkpoint_chunk",
            Self::ShareRequest { .. } => "share_request",
            Self::ShareGranted { .. } => "share_granted",
            Self::ShareDeferred { .. } => "share_deferred",
            Self::EndWants => "end_wants",
            Self::Finish { .. } => "finish",
            Self::TeamSeen { .. } => "team_seen",
            Self::Ack { .. } => "ack",
            Self::EnrollHello(_) => "enroll_hello",
            Self::EnrollCommit { .. } => "enroll_commit",
            Self::EnrollReveal(_) => "enroll_reveal",
            Self::EnrollConfirm(_) => "enroll_confirm",
            Self::EnrollAnchor { .. } => "enroll_anchor",
            Self::EnrollAnchorDone { .. } => "enroll_anchor_done",
            Self::Bye { .. } => "bye",
        }
    }
}

/// What a finished round did. Hard failures are `Err`; these are the soft outcomes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoundSummary {
    pub peer: DeviceId,
    /// Ops that arrived but wait for approval or a missing dependency.
    pub pending_arrived: usize,
    pub applied: usize,
    pub rejected: usize,
    pub duplicates: usize,
    /// The first few reasons ops were refused, for logs.
    pub reject_reasons: Vec<String>,
    /// Chains whose ops stayed refused for order: (author, first seq refused, ops refused).
    pub gaps: Vec<(DeviceId, u64, usize)>,
    pub received: usize,
    pub sent: usize,
    /// Devices proven to have equivocated this round.
    pub forks: Vec<DeviceId>,
    /// Peers that could not prove the pair epoch; the round moved nothing.
    pub behind: Vec<DeviceId>,
    /// Devices whose heads disagree without proof; ask them directly next time.
    pub suspect: Vec<DeviceId>,
    pub epoch_advanced: bool,
    pub first_contact: bool,
    /// Checkpoint the peer announced.
    pub peer_checkpoint: Option<[u8; 32]>,
    /// Devices whose tail the peer has pruned: bootstrap from its checkpoint.
    pub needs_checkpoint: Vec<DeviceId>,
    /// Checkpoint adopted this round (we were behind past the peer's prune floor).
    pub adopted: Option<[u8; 32]>,
    /// The heads the peer announced in its `Heads` frame (the rollback warning of plan 3.4b reads them).
    pub peer_heads: Vec<(DeviceId, u64, [u8; 32])>,
    /// Team rounds: the per-device last formats the Hub sent. Only an active admin receives them (3.15).
    pub formats: Vec<DeviceFormat>,
}

/// What a team round is about (plan 3.4). `seen` is the sink of the signed seen records; without one the
/// round still exchanges an empty `TeamSeen` each way.
pub struct RoundDomain<'a> {
    pub id: DomainId,
    pub kind: DomainKind,
    pub team_format: u16,
    pub min_format: u16,
    pub seen: Option<&'a dyn SeenSink>,
    /// This exact peer id passes the handshake although its row is `Revoked` (never `Compromised`). Client
    /// side: hub-rekey's old-pin round. Server side: the Hub's recovery-veto round. `None` everywhere else.
    pub accept_revoked_peer: Option<DeviceId>,
}

/// Where the seen records of a team round come from and go to (lane H implements it with the Hub tables).
pub trait SeenSink {
    /// The records this side offers to the peer (at most `MAX_HEADS`).
    fn offer(&self) -> Vec<WireSeen>;
    /// The records the peer sent; the sink verifies and stores what it accepts.
    fn accept(&self, from: &DeviceId, records: Vec<WireSeen>);
    /// The per-device last formats the Hub sends to `asker`: empty unless `asker` is an active admin.
    fn formats(&self, _asker: &DeviceId) -> Vec<DeviceFormat> {
        Vec::new()
    }
    /// The Hub side: the `team_format` the authenticated `device` spoke in this round.
    fn record_format(&self, _device: &DeviceId, _format: u16) {}
}

/// Why a team round was refused; downcastable from the `anyhow` error of `run_round_in` and
/// `run_sync_serve_in`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeamRoundError {
    /// The peer's Hello names no domain (or this is a personal round and the peer sent one).
    NoDomain,
    /// The peer's domain, or this database's, is not the round's domain.
    DomainMismatch,
    /// One side speaks a team format below the domain's minimum.
    FormatTooOld { min: u16 },
    /// A frame this kind of round never carries.
    NotAllowed,
}

impl fmt::Display for TeamRoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDomain => write!(f, "the peer named no team domain"),
            Self::DomainMismatch => write!(f, "the peer is talking about another domain"),
            Self::FormatTooOld { min } => write!(f, "update needed: {min}"),
            Self::NotAllowed => write!(f, "this frame is not allowed in a team round"),
        }
    }
}

impl std::error::Error for TeamRoundError {}

/// Frames a team round carries: one exhaustive `match` with no wildcard, so a new `SyncMsg` variant does
/// not compile until someone classifies it. The checkpoint, share-release and enrollment frames belong to
/// the personal ring.
fn team_frame_allowed(m: &SyncMsg) -> bool {
    match m {
        SyncMsg::Hello(_)
        | SyncMsg::Auth { .. }
        | SyncMsg::Prove { .. }
        | SyncMsg::Heads(_)
        | SyncMsg::WantTail { .. }
        | SyncMsg::Tail { .. }
        | SyncMsg::EndWants
        | SyncMsg::Finish { .. }
        | SyncMsg::Ack { .. }
        | SyncMsg::Bye { .. }
        | SyncMsg::TeamSeen { .. } => true,
        SyncMsg::Pruned { .. }
        | SyncMsg::WantCheckpoint { .. }
        | SyncMsg::CheckpointChunk { .. }
        | SyncMsg::ShareRequest { .. }
        | SyncMsg::ShareGranted { .. }
        | SyncMsg::ShareDeferred { .. }
        | SyncMsg::EnrollHello(_)
        | SyncMsg::EnrollCommit { .. }
        | SyncMsg::EnrollReveal(_)
        | SyncMsg::EnrollConfirm(_)
        | SyncMsg::EnrollAnchor { .. }
        | SyncMsg::EnrollAnchorDone { .. } => false,
    }
}

/// A frame pipe. The SSH `Conn` implements it; tests use an in-memory pair.
pub trait SyncLink {
    fn send(&mut self, v: &Value) -> Result<()>;
    fn recv(&mut self) -> Result<Value>;
    /// First frame of a client (carries the connect-to-hello deadline).
    fn recv_first(&mut self) -> Result<Value> {
        self.recv()
    }
}

impl SyncLink for super::transport::Conn {
    fn send(&mut self, v: &Value) -> Result<()> {
        Ok(Self::send(self, v)?)
    }

    fn recv(&mut self) -> Result<Value> {
        Ok(Self::recv(self)?)
    }

    fn recv_first(&mut self) -> Result<Value> {
        Ok(self.recv_hello()?)
    }
}

/// Why a round ended early without being a failure of this side.
#[derive(Debug)]
enum Stop {
    Behind,
    PeerBye(String),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::Behind => write!(f, "pair epoch not provable"),
            Stop::PeerBye(r) => write!(f, "peer ended the round: {r}"),
        }
    }
}

impl std::error::Error for Stop {}

pub(crate) struct Session<'a, L: SyncLink> {
    link: &'a mut L,
    role: u8,
    pub(crate) tr: Transcript,
    first: bool,
    /// `Some` in a team round: no pair ratchet, the team frame allow-list, no ring epilogue.
    dom: Option<&'a RoundDomain<'a>>,
}

impl<'a, L: SyncLink> Session<'a, L> {
    pub(crate) fn new(link: &'a mut L, client: bool) -> Self {
        Self {
            link,
            role: if client { CLIENT } else { SERVER },
            tr: Transcript::new(),
            first: client,
            dom: None,
        }
    }

    fn in_domain(mut self, dom: Option<&'a RoundDomain<'a>>) -> Self {
        self.dom = dom;
        self
    }

    pub(crate) fn send(&mut self, m: &SyncMsg) -> Result<()> {
        let v = serde_json::to_value(m)?;
        self.tr.absorb(self.role, &serde_json::to_vec(&v)?);
        self.link.send(&v)
    }

    pub(crate) fn recv(&mut self) -> Result<SyncMsg> {
        let v = if std::mem::take(&mut self.first) {
            self.link.recv_first()?
        } else {
            self.link.recv()?
        };
        self.tr.absorb(1 - self.role, &serde_json::to_vec(&v)?);
        let m: SyncMsg = serde_json::from_value(v).map_err(|e| anyhow!("malformed frame: {e}"))?;
        if self.dom.is_some() && !team_frame_allowed(&m) {
            return Err(TeamRoundError::NotAllowed.into());
        }
        if let SyncMsg::Bye { reason } = &m {
            return Err(Stop::PeerBye(reason.chars().take(MAX_REASON_BYTES).collect()).into());
        }
        Ok(m)
    }

    pub(crate) fn bye(&mut self, reason: &str) {
        let _ = self.send(&SyncMsg::Bye {
            reason: reason.into(),
        });
    }

    fn unexpected<T>(&self, want: &str, got: &SyncMsg) -> Result<T> {
        bail!("protocol violation: expected {want}, got {}", got.name())
    }

    fn peer_role(&self) -> u8 {
        1 - self.role
    }
}

struct Peer {
    id: DeviceId,
    ed: [u8; 32],
    nonce: [u8; 32],
    checkpoint: Option<[u8; 32]>,
}

struct Shared {
    peer: Peer,
    round_key: [u8; 32],
    /// The state to advance at the end; `None` for a first contact.
    pair: Option<PairState>,
    claimed: Option<u64>,
    exchange_key: [u8; 32],
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
}

fn random32() -> [u8; 32] {
    let mut b = [0u8; 32];
    OsRng.fill_bytes(&mut b);
    b
}

fn valid_device_id(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn device_row(store: &LauncherStore, id: &DeviceId) -> Result<Option<super::oplog::DeviceRow>> {
    Ok(store.sync_devices()?.into_iter().find(|d| d.id == *id))
}

/// Hello, Auth and Prove. Returns the shared context or ends the round (`Stop::Behind`, errors).
fn handshake<L: SyncLink>(
    s: &mut Session<'_, L>,
    store: &LauncherStore,
    id: &DeviceIdentity,
    expect: Option<&DeviceId>,
    seen: &mut Option<DeviceId>,
) -> Result<Shared> {
    let me = id.public().device_id();
    let eph = EphemeralSecret::random_from_rng(OsRng);
    let my_hello = Hello {
        proto: PROTO_MAX,
        min_proto: PROTO_MIN,
        device_id: me.clone(),
        nonce: random32(),
        eph: XPublic::from(&eph).to_bytes(),
        checkpoint: if s.dom.is_some() {
            None
        } else {
            store.sync_checkpoint_head().ok().flatten()
        },
        domain: s.dom.map(|d| d.id.hex()),
        team_format: s.dom.filter(|_| s.role == CLIENT).map(|d| d.team_format),
        domain_min_format: s.dom.filter(|_| s.role == SERVER).map(|d| d.min_format),
    };
    let client = s.role == CLIENT;
    let their_hello = if client {
        let SyncMsg::Hello(h) = s.recv()? else {
            bail!("protocol violation: expected hello")
        };
        s.send(&SyncMsg::Hello(my_hello.clone()))?;
        h
    } else {
        s.send(&SyncMsg::Hello(my_hello.clone()))?;
        match s.recv()? {
            SyncMsg::Hello(h) => h,
            other => return s.unexpected("hello", &other),
        }
    };
    match (s.dom, &their_hello.domain) {
        (None, None) => {}
        (Some(d), Some(h)) if *h == d.id.hex() => {}
        (None, Some(_)) | (Some(_), Some(_)) => {
            s.bye("domain mismatch");
            return Err(TeamRoundError::DomainMismatch.into());
        }
        (Some(_), None) => {
            s.bye("domain required");
            return Err(TeamRoundError::NoDomain.into());
        }
    }
    if their_hello.proto < PROTO_MIN
        || their_hello.min_proto > PROTO_MAX
        || their_hello.proto < their_hello.min_proto
    {
        s.bye("no common protocol version");
        bail!(
            "no common protocol version (peer speaks {}..{})",
            their_hello.min_proto,
            their_hello.proto
        );
    }
    if !valid_device_id(&their_hello.device_id) {
        s.bye("bad device id");
        bail!("peer sent a malformed device id");
    }
    if let Some(want) = expect {
        ensure!(
            their_hello.device_id == *want,
            "peer is {}, expected {want}",
            their_hello.device_id
        );
    }
    if their_hello.device_id == me {
        s.bye("talking to myself");
        bail!("peer presents this device's own id");
    }
    let row = match device_row(store, &their_hello.device_id)? {
        Some(r) => r,
        None => {
            s.bye("unknown device");
            bail!("device {} is not enrolled", their_hello.device_id);
        }
    };
    // A Revoked row passes only for the one peer the round names (hub-rekey's old-pin round on the client,
    // the Hub's recovery-veto round on the server), never a Compromised one.
    let revoked_ok = row.status == DeviceStatus::Revoked
        && s.dom
            .and_then(|d| d.accept_revoked_peer.as_ref())
            .is_some_and(|p| *p == row.id);
    if !revoked_ok
        && matches!(
            row.status,
            DeviceStatus::Compromised | DeviceStatus::Revoked
        )
    {
        s.bye("device refused");
        bail!("device {} is {:?}", row.id, row.status);
    }
    *seen = Some(row.id.clone());
    let peer = Peer {
        id: row.id.clone(),
        ed: row.public.ed25519_pub,
        nonce: their_hello.nonce,
        checkpoint: their_hello.checkpoint,
    };

    // Auth: sign / verify the transcript so far (both hellos).
    let verify_msg = s.tr.labelled("auth", s.peer_role());
    let sign_msg = s.tr.labelled("auth", s.role);
    let my_auth = SyncMsg::Auth {
        sig: id.sign(&sign_msg),
    };
    let their_sig = if client {
        s.send(&my_auth)?;
        match s.recv()? {
            SyncMsg::Auth { sig } => sig,
            other => return s.unexpected("auth", &other),
        }
    } else {
        let sig = match s.recv()? {
            SyncMsg::Auth { sig } => sig,
            other => return s.unexpected("auth", &other),
        };
        s.send(&my_auth)?;
        sig
    };
    // The server's signature covers the client's auth too in its own view; both signed the same
    // snapshot (taken before either auth frame), so verification uses the snapshot.
    if !verify(&peer.ed, &verify_msg, &their_sig) {
        bail!("peer failed to prove possession of its device key");
    }
    if let Some(d) = s.dom {
        // After Auth, so an anonymous caller learns no version.
        if client {
            let min = their_hello.domain_min_format.unwrap_or(0).max(d.min_format);
            if d.team_format < min {
                s.bye(&format!("update needed: {min}"));
                return Err(TeamRoundError::FormatTooOld { min }.into());
            }
        } else {
            let theirs = their_hello.team_format.unwrap_or(0);
            if let Some(sink) = d.seen {
                sink.record_format(&peer.id, theirs);
            }
            if theirs < d.min_format {
                s.bye(&format!("update needed: {}", d.min_format));
                return Err(TeamRoundError::FormatTooOld { min: d.min_format }.into());
            }
        }
    }

    // Prove: pair epoch and MAC.
    let (client_nonce, server_nonce) = if client {
        (my_hello.nonce, peer.nonce)
    } else {
        (peer.nonce, my_hello.nonce)
    };
    let shared_secret = eph.diffie_hellman(&XPublic::from(their_hello.eph));
    let hello_hash = {
        let mut t = Transcript::new();
        t.absorb(CLIENT, &client_nonce);
        t.absorb(SERVER, &server_nonce);
        t.hash()
    };
    let exchange_key = pair_key_from_exchange(shared_secret.as_bytes(), &hello_hash);
    let state = if s.dom.is_some() {
        None
    } else {
        load_pair(store, &peer.id)?
    };
    let my_claim = state.as_ref().map(|p| p.epoch);
    let my_key = state.as_ref().map_or(exchange_key, |p| p.key);
    let prove_sign = s.tr.labelled("prove", s.role);
    let (claimed, their_mac) = if client {
        s.send(&SyncMsg::Prove {
            epoch: my_claim,
            mac: epoch_mac(&my_key, &prove_sign),
        })?;
        let snapshot = s.tr.labelled("prove", s.peer_role());
        match s.recv()? {
            SyncMsg::Prove { epoch, mac } => (epoch, (mac, snapshot)),
            other => return s.unexpected("prove", &other),
        }
    } else {
        let snapshot = s.tr.labelled("prove", s.peer_role());
        let got = match s.recv()? {
            SyncMsg::Prove { epoch, mac } => (epoch, (mac, snapshot)),
            other => return s.unexpected("prove", &other),
        };
        let sign = s.tr.labelled("prove", s.role);
        s.send(&SyncMsg::Prove {
            epoch: my_claim,
            mac: epoch_mac(&my_key, &sign),
        })?;
        got
    };

    // Verify the peer's claim against my state.
    let verifying_key = match (&state, claimed) {
        (None, None) => Some(exchange_key),
        (Some(p), Some(c)) => p.key_for_claim(c, client),
        _ => None,
    };
    let proven = verifying_key.is_some_and(|k| epoch_mac_verify(&k, &their_mac.1, &their_mac.0));
    if !proven {
        s.bye("behind");
        return Err(Stop::Behind.into());
    }
    // The round key is the client's: its claim fixes the epoch both sides use.
    let client_claim = if client { my_claim } else { claimed };
    let round_key = match (&state, client_claim) {
        (Some(p), Some(c)) if !client => p.key_for_claim(c, false).expect("verified above"),
        (Some(p), _) => p.key,
        (None, _) => exchange_key,
    };
    let mut pair = state;
    if let (false, Some(p), Some(c)) = (client, pair.as_mut(), client_claim) {
        p.settle(c);
    }
    Ok(Shared {
        peer,
        round_key,
        pair,
        claimed,
        exchange_key,
        client_nonce,
        server_nonce,
    })
}

fn heads_msg(store: &LauncherStore, id: &DeviceIdentity) -> Result<HeadsMsg> {
    let me = id.public().device_id();
    let chain = store.sync_chain_heads()?;
    let own = chain
        .iter()
        .find(|(d, _, _)| *d == me)
        .map(|(_, seq, hash)| WireHead::from(&SignedHead::sign(id, *seq, *hash)));
    let heads = chain
        .iter()
        .take(MAX_HEADS)
        .map(|(d, s, h)| HeadRef {
            device_id: d.clone(),
            seq: *s,
            hash: *h,
        })
        .collect();
    let gossip = store.with_conn(|conn| {
        let mut st = conn.prepare(
            "SELECT device_id, MAX(seq), chain_hash, signature FROM sync_head_attests
             WHERE length(signature) = 64 AND device_id != ?1 GROUP BY device_id LIMIT ?2",
        )?;
        let rows = st
            .query_map(rusqlite::params![me, MAX_GOSSIP_HEADS as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(d, s, h, sig)| {
                Some(WireHead {
                    device_id: d,
                    seq: s as u64,
                    hash: h.try_into().ok()?,
                    sig: sig.try_into().ok()?,
                })
            })
            .collect::<Vec<_>>())
    })?;
    let mut forks = Vec::new();
    // A proof is two whole ops: a byte budget for all of them keeps the Heads frame writable.
    let mut budget = MAX_FORK_BYTES;
    for d in store.sync_devices()? {
        if d.status == DeviceStatus::Compromised && forks.len() < MAX_FORK_PROOFS {
            if let Some(e) = store.sync_fork_evidence(&d.id)? {
                let proof = WireFork::of(&e);
                // The peer derives the fork from the tails it pulls anyway.
                let size = serde_json::to_vec(&proof).map_or(usize::MAX, |v| v.len());
                if size <= budget {
                    budget -= size;
                    forks.push(proof);
                }
            }
        }
    }
    Ok(HeadsMsg {
        heads,
        own,
        gossip,
        forks,
    })
}

fn note_fork(store: &LauncherStore, dev: &DeviceId, sum: &mut RoundSummary) -> Result<()> {
    if device_row(store, dev)?.is_some_and(|d| d.status == DeviceStatus::Compromised)
        && !sum.forks.contains(dev)
    {
        sum.forks.push(dev.clone());
    }
    Ok(())
}

fn check_len(what: &str, n: usize, max: usize) -> Result<()> {
    ensure!(
        n <= max,
        "protocol violation: {what} has {n} entries, the cap is {max}"
    );
    Ok(())
}

/// Gossip and fork proofs from a `Heads` message; unsigned head claims that contradict ours.
fn absorb_heads(store: &LauncherStore, h: &HeadsMsg, sum: &mut RoundSummary) -> Result<()> {
    check_len("heads", h.heads.len(), MAX_HEADS)?;
    check_len("gossip", h.gossip.len(), MAX_GOSSIP_HEADS)?;
    check_len("fork proofs", h.forks.len(), MAX_FORK_PROOFS)?;
    for head in h.own.iter().chain(h.gossip.iter()) {
        // A bad entry is skipped: one stored claim must not stop every round that carries it.
        if !valid_device_id(&head.device_id) {
            continue;
        }
        let sh: SignedHead = head.clone().into();
        if matches!(store.sync_record_head(&sh)?, HeadVerdict::Fork) {
            note_fork(store, &sh.device_id, sum)?;
        }
    }
    Ok(())
}

/// Fork proofs a peer forwarded. Run after the pulls, so the chains they refer to are here.
fn absorb_forks(store: &LauncherStore, h: &HeadsMsg, sum: &mut RoundSummary) -> Result<()> {
    for f in &h.forks {
        match f {
            WireFork::Ops { a, b } => {
                let (a, b) = (a.decode()?, b.decode()?);
                let dev = a.device_id.clone();
                store.sync_ingest(a)?;
                store.sync_ingest(b)?;
                note_fork(store, &dev, sum)?;
            }
            WireFork::OpAndHead { op, head } => {
                let op = op.decode()?;
                let dev = op.device_id.clone();
                store.sync_ingest(op)?;
                store.sync_record_head(&head.clone().into())?;
                note_fork(store, &dev, sum)?;
            }
            WireFork::Heads { a, b } => {
                store.sync_record_head(&a.clone().into())?;
                store.sync_record_head(&b.clone().into())?;
                note_fork(store, &a.device_id, sum)?;
            }
        }
    }
    Ok(())
}

fn my_heads(store: &LauncherStore) -> Result<BTreeMap<DeviceId, (u64, [u8; 32])>> {
    Ok(store
        .sync_chain_heads()?
        .into_iter()
        .map(|(d, s, h)| (d, (s, h)))
        .collect())
}

/// Sort per chain, ingest, and retry what failed only for order (gap) once the rest landed.
pub(crate) fn ingest_ops(
    store: &LauncherStore,
    ops: Vec<Op>,
    sum: &mut RoundSummary,
) -> Result<bool> {
    let mut queue = ops;
    queue.sort_by(|a, b| (&a.device_id, a.seq).cmp(&(&b.device_id, b.seq)));
    let mut any = false;
    for _pass in 0..4 {
        let mut retry = Vec::new();
        let mut progress = false;
        // One transaction for the whole pass: a frame of ops costs one commit.
        let outcomes = store.sync_ingest_batch(queue.clone())?;
        for (op, outcome) in queue.into_iter().zip(outcomes) {
            match outcome {
                IngestOutcome::Applied => {
                    sum.applied += 1;
                    progress = true;
                }
                IngestOutcome::Pending => {
                    sum.pending_arrived += 1;
                    progress = true;
                }
                IngestOutcome::ForkProof(a, _) => {
                    note_fork(store, &a.device_id, sum)?;
                    progress = true;
                }
                IngestOutcome::Rejected(why) if why == "duplicate op" => sum.duplicates += 1,
                IngestOutcome::Rejected(why) if why.starts_with("gap:") => retry.push(op),
                IngestOutcome::Rejected(why) => {
                    sum.rejected += 1;
                    if sum.reject_reasons.len() < 8 {
                        sum.reject_reasons.push(why);
                    }
                }
            }
        }
        any |= progress;
        if retry.is_empty() || !progress {
            sum.rejected += retry.len();
            for op in &retry {
                match sum.gaps.iter_mut().find(|g| g.0 == op.device_id) {
                    Some(g) => g.2 += 1,
                    None => sum.gaps.push((op.device_id.clone(), op.seq, 1)),
                }
            }
            break;
        }
        queue = retry;
    }
    Ok(any)
}

/// Ask for every tail the peer has beyond ours; ingest as it arrives.
fn pull<L: SyncLink>(
    s: &mut Session<'_, L>,
    store: &LauncherStore,
    theirs: &[HeadRef],
    sum: &mut RoundSummary,
) -> Result<()> {
    let mut asked = 0usize;
    let mut total = 0usize;
    let mut conflicts: BTreeSet<DeviceId> = BTreeSet::new();
    for _pass in 0..64 {
        let mine = my_heads(store)?;
        let mut progressed = false;
        for h in theirs {
            let (have, my_hash) = mine.get(&h.device_id).copied().unwrap_or((0, [0; 32]));
            let after = if h.seq > have {
                have
            } else if h.seq == have
                && have > 0
                && h.hash != my_hash
                && conflicts.insert(h.device_id.clone())
            {
                have - 1
            } else {
                continue;
            };
            asked += 1;
            check_len("want_tail requests", asked, MAX_WANTS_PER_PHASE)?;
            s.send(&SyncMsg::WantTail {
                device_id: h.device_id.clone(),
                after_seq: after,
            })?;
            match s.recv()? {
                SyncMsg::Tail { device_id, ops } => {
                    ensure!(
                        device_id == h.device_id,
                        "protocol violation: tail for the wrong device"
                    );
                    check_len("tail", ops.len(), MAX_OPS_PER_TAIL)?;
                    total += ops.len();
                    check_len("ops this round", total, MAX_OPS_PER_ROUND)?;
                    let decoded = ops
                        .iter()
                        .map(|w| w.decode())
                        .collect::<Result<Vec<_>>>()
                        .map_err(|e| anyhow!("protocol violation: malformed op: {e}"))?;
                    for op in &decoded {
                        ensure!(
                            op.device_id == h.device_id && op.seq > after,
                            "protocol violation: op outside the requested range"
                        );
                    }
                    sum.received += decoded.len();
                    progressed |= ingest_ops(store, decoded, sum)?;
                }
                SyncMsg::Pruned { device_id, .. } => {
                    ensure!(
                        device_id == h.device_id,
                        "protocol violation: pruned for the wrong device"
                    );
                    if !sum.needs_checkpoint.contains(&device_id) {
                        sum.needs_checkpoint.push(device_id);
                    }
                    // The peer announced a checkpoint in its hello: take it.
                    if let (None, Some(hash)) = (sum.adopted, sum.peer_checkpoint) {
                        if let Some(bytes) = fetch_checkpoint(s, hash)? {
                            let peer = sum.peer.clone();
                            store
                                .sync_checkpoint_accept(&bytes, &peer, true)
                                .map_err(|e| anyhow!("checkpoint rejected: {e:#}"))?;
                            sum.adopted = Some(hash);
                            progressed = true;
                        }
                    }
                }
                other => return s.unexpected("tail", &other),
            }
        }
        if !progressed {
            break;
        }
    }
    // Proposals we know as ops but cannot verify yet: fetch their blobs.
    for hash in store.sync_checkpoint_missing()? {
        if let Some(bytes) = fetch_checkpoint(s, hash)? {
            let peer = sum.peer.clone();
            // A bad blob is the peer's problem, not a failed round.
            let _ = store.sync_checkpoint_accept(&bytes, &peer, false);
        }
    }
    s.send(&SyncMsg::EndWants)?;
    for (dev, (seq, hash)) in my_heads(store)? {
        if let Some(h) = theirs.iter().find(|h| h.device_id == dev) {
            if h.seq == seq
                && h.hash != hash
                && !sum.forks.contains(&dev)
                && !sum.suspect.contains(&dev)
            {
                store.sync_mark_suspect(&dev)?;
                sum.suspect.push(dev);
            }
        }
    }
    Ok(())
}

/// Largest checkpoint bundle we accept from a peer.
pub(crate) const MAX_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;

/// Ask the peer for a checkpoint bundle chunk by chunk. `None`: it does not
/// hold the blob. The bytes are untrusted; the store verifies them.
fn fetch_checkpoint<L: SyncLink>(
    s: &mut Session<'_, L>,
    hash: [u8; 32],
) -> Result<Option<Vec<u8>>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total: Option<u64> = None;
    loop {
        s.send(&SyncMsg::WantCheckpoint {
            hash,
            offset: buf.len() as u64,
        })?;
        match s.recv()? {
            SyncMsg::CheckpointChunk {
                hash: h,
                offset,
                total: t,
                data,
            } => {
                ensure!(
                    h == hash && offset == buf.len() as u64,
                    "protocol violation: checkpoint chunk out of order"
                );
                ensure!(
                    data.len() <= CHECKPOINT_CHUNK_BYTES,
                    "protocol violation: checkpoint chunk too large"
                );
                if t == 0 {
                    return Ok(None);
                }
                ensure!(
                    t <= MAX_CHECKPOINT_BYTES && total.is_none_or(|p| p == t),
                    "protocol violation: bad checkpoint length"
                );
                total = Some(t);
                ensure!(
                    !data.is_empty(),
                    "protocol violation: empty checkpoint chunk"
                );
                buf.extend_from_slice(&data);
                ensure!(
                    buf.len() as u64 <= t,
                    "protocol violation: checkpoint longer than announced"
                );
                if buf.len() as u64 == t {
                    return Ok(Some(buf));
                }
            }
            other => return s.unexpected("checkpoint_chunk", &other),
        }
    }
}

fn serve_wants<L: SyncLink>(
    s: &mut Session<'_, L>,
    store: &LauncherStore,
    sum: &mut RoundSummary,
) -> Result<()> {
    let mut n = 0usize;
    loop {
        match s.recv()? {
            SyncMsg::WantTail {
                device_id,
                after_seq,
            } => {
                n += 1;
                check_len("want_tail requests", n, MAX_WANTS_PER_PHASE)?;
                ensure!(
                    valid_device_id(&device_id),
                    "protocol violation: malformed device id in want_tail"
                );
                let tail = match store.sync_chain_tail(&device_id, after_seq) {
                    Ok(t) => t,
                    Err(e) => match e.downcast_ref::<super::oplog::Pruned>() {
                        Some(p) => {
                            s.send(&SyncMsg::Pruned {
                                device_id,
                                floor_seq: p.floor_seq,
                            })?;
                            continue;
                        }
                        None => return Err(e),
                    },
                };
                let mut ops = Vec::new();
                let mut bytes = 0usize;
                for op in tail {
                    let w = WireOp::of(&op);
                    if !ops.is_empty() && bytes + w.cost() > TAIL_FRAME_BUDGET {
                        break;
                    }
                    bytes += w.cost();
                    ops.push(w);
                    if ops.len() == MAX_OPS_PER_TAIL {
                        break;
                    }
                }
                sum.sent += ops.len();
                s.send(&SyncMsg::Tail { device_id, ops })?;
            }
            SyncMsg::WantCheckpoint { hash, offset } => {
                n += 1;
                check_len("want requests", n, MAX_WANTS_PER_PHASE)?;
                let bytes = store.sync_checkpoint_bytes(&hash)?.unwrap_or_default();
                let start = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                let end = (start + CHECKPOINT_CHUNK_BYTES).min(bytes.len());
                s.send(&SyncMsg::CheckpointChunk {
                    hash,
                    offset,
                    total: bytes.len() as u64,
                    data: bytes[start..end].to_vec(),
                })?;
            }
            SyncMsg::EndWants => return Ok(()),
            other => return s.unexpected("want_tail, want_checkpoint or end_wants", &other),
        }
    }
}

fn exchange<L: SyncLink>(
    s: &mut Session<'_, L>,
    store: &LauncherStore,
    id: &DeviceIdentity,
    client: bool,
    peer: &DeviceId,
    sum: &mut RoundSummary,
) -> Result<()> {
    let mine = heads_msg(store, id)?;
    let theirs = if client {
        s.send(&SyncMsg::Heads(mine))?;
        match s.recv()? {
            SyncMsg::Heads(h) => h,
            other => return s.unexpected("heads", &other),
        }
    } else {
        let h = match s.recv()? {
            SyncMsg::Heads(h) => h,
            SyncMsg::ShareRequest {
                host_uid,
                request_id,
                eph,
                epoch,
            } => {
                // The trust-session path: this session carries one request instead of a sync.
                let now = crate::store::now_ts();
                let reply = match super::quorum::trust_grant(
                    store, id, peer, &host_uid, epoch, &eph, now,
                ) {
                    Ok((sealed, opened)) => {
                        if let Some(body) = opened {
                            store.sync_append_local(id, body)?;
                        }
                        SyncMsg::ShareGranted { request_id, sealed }
                    }
                    Err(e) => SyncMsg::ShareDeferred {
                        request_id,
                        reason: format!("{e:#}").chars().take(MAX_REASON_BYTES).collect(),
                    },
                };
                s.send(&reply)?;
                return Ok(());
            }
            other => return s.unexpected("heads", &other),
        };
        s.send(&SyncMsg::Heads(mine))?;
        h
    };
    sum.peer_heads = theirs
        .heads
        .iter()
        .map(|h| (h.device_id.clone(), h.seq, h.hash))
        .collect();
    if s.dom.is_some() {
        team_seen(s, peer, client, sum)?;
    } else {
        absorb_heads(store, &theirs, sum)?;
    }
    if client {
        pull(s, store, &theirs.heads, sum)?;
        serve_wants(s, store, sum)?;
    } else {
        serve_wants(s, store, sum)?;
        // The client's heads may have moved by what we just ingested from forks; use the received list.
        pull(s, store, &theirs.heads, sum)?;
    }
    if s.dom.is_some() {
        // Fork evidence of a team domain is recorded by lane P's team evidence path, never as `compromised`.
        return Ok(());
    }
    absorb_forks(store, &theirs, sum)
}

/// The one `TeamSeen` frame each way, right after `Heads` (client sends first, like `Heads`). The sink
/// verifies what it accepts; the formats come from the Hub and only reach an active admin.
fn team_seen<L: SyncLink>(
    s: &mut Session<'_, L>,
    peer: &DeviceId,
    client: bool,
    sum: &mut RoundSummary,
) -> Result<()> {
    let dom = s.dom.expect("a team round");
    let records = dom.seen.map(|k| k.offer()).unwrap_or_default();
    check_len("seen records", records.len(), MAX_HEADS)?;
    let formats = if client {
        Vec::new()
    } else {
        dom.seen.map(|k| k.formats(peer)).unwrap_or_default()
    };
    let mine = SyncMsg::TeamSeen { records, formats };
    let theirs = if client {
        s.send(&mine)?;
        s.recv()?
    } else {
        let got = s.recv()?;
        s.send(&mine)?;
        got
    };
    let (records, formats) = match theirs {
        SyncMsg::TeamSeen { records, formats } => (records, formats),
        other => return s.unexpected("team_seen", &other),
    };
    check_len("seen records", records.len(), MAX_HEADS)?;
    check_len("device formats", formats.len(), MAX_HEADS)?;
    if let Some(k) = dom.seen {
        k.accept(peer, records);
    }
    if client {
        sum.formats = formats;
    }
    Ok(())
}

fn finish<L: SyncLink>(
    s: &mut Session<'_, L>,
    store: &LauncherStore,
    ctx: Shared,
    sum: &mut RoundSummary,
) -> Result<()> {
    let client = s.role == CLIENT;
    // A team round keeps no pair state (plan 3.4): the ratchet would refuse every member of a restored Hub.
    let team = s.dom.is_some();
    let next_of =
        |key: &[u8; 32]| ratchet_epoch(key, &round_nonce(&ctx.client_nonce, &ctx.server_nonce));
    let peer = ctx.peer.id.clone();
    if client {
        let mac = epoch_mac(&ctx.round_key, &s.tr.labelled("finish", CLIENT));
        s.send(&SyncMsg::Finish { mac })?;
        let want = s.tr.labelled("finish", SERVER);
        let SyncMsg::Finish { mac } = s.recv()? else {
            bail!("protocol violation: expected finish")
        };
        ensure!(
            epoch_mac_verify(&ctx.round_key, &want, &mac),
            "transcript MAC mismatch: the round was altered"
        );
        let (state, advanced) = match ctx.pair {
            Some(p) => (
                PairState {
                    epoch: p.epoch + 1,
                    key: next_of(&ctx.round_key),
                    next: None,
                    prev: Some(ctx.round_key),
                },
                true,
            ),
            None => (PairState::fresh(ctx.exchange_key), false),
        };
        if !team {
            save_pair(store, &peer, &state)?;
        }
        sum.epoch_advanced = advanced;
        let ack = epoch_mac(&ctx.round_key, &s.tr.labelled("ack", CLIENT));
        s.send(&SyncMsg::Ack { mac: ack })?;
    } else {
        let want = s.tr.labelled("finish", CLIENT);
        let SyncMsg::Finish { mac } = s.recv()? else {
            bail!("protocol violation: expected finish")
        };
        ensure!(
            epoch_mac_verify(&ctx.round_key, &want, &mac),
            "transcript MAC mismatch: the round was altered"
        );
        let mac = epoch_mac(&ctx.round_key, &s.tr.labelled("finish", SERVER));
        s.send(&SyncMsg::Finish { mac })?;
        let ack_label = s.tr.labelled("ack", CLIENT);
        // Provisional until the acknowledgement arrives: a round that dies here must not strand
        // an honest client that already committed.
        let provisional = ctx.pair.map(|mut p| {
            p.next = Some(next_of(&ctx.round_key));
            p
        });
        if !team {
            match &provisional {
                Some(p) => save_pair(store, &peer, p)?,
                // First contact: keep the new key at once, the client holds it already.
                None => save_pair(store, &peer, &PairState::fresh(ctx.exchange_key))?,
            }
        }
        let SyncMsg::Ack { mac } = s.recv()? else {
            bail!("protocol violation: expected ack")
        };
        ensure!(
            epoch_mac_verify(&ctx.round_key, &ack_label, &mac),
            "acknowledgement MAC mismatch"
        );
        let state = match provisional {
            Some(p) => PairState {
                epoch: p.epoch + 1,
                key: p.next.unwrap(),
                next: None,
                prev: None,
            },
            None => PairState::fresh(ctx.exchange_key),
        };
        if !team {
            save_pair(store, &peer, &state)?;
        }
        sum.epoch_advanced = ctx.claimed.is_some();
    }
    Ok(())
}

fn conclude(
    res: Result<()>,
    mut sum: RoundSummary,
    peer_hint: Option<&DeviceId>,
) -> Result<RoundSummary> {
    match res {
        Ok(()) => Ok(sum),
        Err(e) => match e.downcast_ref::<Stop>() {
            Some(Stop::Behind) => {
                if let Some(p) = peer_hint {
                    sum.behind.push(p.clone());
                }
                Ok(sum)
            }
            Some(Stop::PeerBye(r)) if r == "behind" => {
                if let Some(p) = peer_hint {
                    sum.behind.push(p.clone());
                }
                Ok(sum)
            }
            _ => Err(e),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn round<L: SyncLink>(
    link: &mut L,
    store: &LauncherStore,
    id: &DeviceIdentity,
    expect: Option<&DeviceId>,
    client: bool,
    sum: &mut RoundSummary,
    peer_seen: &mut Option<DeviceId>,
    dom: Option<&RoundDomain<'_>>,
) -> Result<()> {
    if let Some(d) = dom {
        // A team round runs only on the database of its own domain.
        let (kind, id) = store.with_conn(super::domain_gate::kind_of)?;
        ensure!(
            kind == d.kind && id == Some(d.id),
            TeamRoundError::DomainMismatch
        );
    }
    let mut s = Session::new(link, client).in_domain(dom);
    let ctx = handshake(&mut s, store, id, expect, peer_seen)?;
    sum.peer = ctx.peer.id.clone();
    sum.first_contact = ctx.pair.is_none();
    sum.peer_checkpoint = ctx.peer.checkpoint;
    exchange(&mut s, store, id, client, &ctx.peer.id.clone(), sum)?;
    finish(&mut s, store, ctx, sum)
}

/// Answer of the trust-session path.
#[derive(Debug, PartialEq, Eq)]
pub enum ShareReply {
    /// The share sealed to the request's ephemeral key (`share_release::unwrap_share_response`).
    Granted(Vec<u8>),
    /// The holder will not release under a certificate: try the attended path.
    Deferred(String),
}

/// What a requester asks of a holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareAsk {
    pub host_uid: [u8; 16],
    pub epoch: u64,
    /// Ephemeral X25519 public key the answer is sealed to.
    pub eph: [u8; 32],
    pub request_id: u64,
}

/// Client side of the trust-session path: an authenticated session against holder `peer` that carries
/// one `ShareRequest` instead of a sync.
pub fn run_share_request<L: SyncLink>(
    conn: &mut L,
    store: &LauncherStore,
    id: &DeviceIdentity,
    peer: &DeviceId,
    ask: &ShareAsk,
) -> Result<ShareReply> {
    let mut s = Session::new(conn, true);
    let mut seen = Some(peer.clone());
    let ctx = handshake(&mut s, store, id, Some(peer), &mut seen)?;
    let request_id = ask.request_id;
    s.send(&SyncMsg::ShareRequest {
        host_uid: ask.host_uid,
        request_id,
        eph: ask.eph,
        epoch: ask.epoch,
    })?;
    let reply = match s.recv()? {
        SyncMsg::ShareGranted {
            request_id: r,
            sealed,
        } if r == request_id => ShareReply::Granted(sealed),
        SyncMsg::ShareDeferred {
            request_id: r,
            reason,
        } if r == request_id => ShareReply::Deferred(reason),
        other => return s.unexpected("share_granted or share_deferred", &other),
    };
    let mut sum = RoundSummary {
        peer: peer.clone(),
        ..Default::default()
    };
    finish(&mut s, store, ctx, &mut sum)?;
    Ok(reply)
}

/// Client side: one round against `peer` over `conn`.
pub fn run_round<L: SyncLink>(
    conn: &mut L,
    store: &LauncherStore,
    id: &DeviceIdentity,
    peer: &DeviceId,
) -> Result<RoundSummary> {
    let mut sum = RoundSummary {
        peer: peer.clone(),
        ..Default::default()
    };
    let mut seen = Some(peer.clone());
    let res = round(conn, store, id, Some(peer), true, &mut sum, &mut seen, None);
    // Whatever arrived is checked against the stage 3 rules even if the round ended badly.
    ring_epilogue(store, id);
    conclude(res, sum, Some(peer))
}

/// Server side (`sshub sync-serve`): answer one round from any enrolled device.
pub fn run_sync_serve<L: SyncLink>(
    store: &LauncherStore,
    id: &DeviceIdentity,
    conn: &mut L,
) -> Result<RoundSummary> {
    let mut sum = RoundSummary::default();
    let mut seen = None;
    let res = round(conn, store, id, None, false, &mut sum, &mut seen, None);
    ring_epilogue(store, id);
    conclude(res, sum, seen.as_ref())
}

/// What a personal round does after it ended, however it ended: the stage 3 screening of what arrived and
/// the checkpoint driver. A team round never calls it (plan B1: a member's terminal would append a
/// `CheckpointPropose` at 5000 ops).
fn ring_epilogue(store: &LauncherStore, id: &DeviceIdentity) {
    #[cfg(test)]
    tests::EPILOGUES.with(|c| c.set(c.get() + 1));
    let _ = super::screen::screen_pending(store, crate::store::now_ts());
    let _ = super::checkpoint_driver::after_round(
        store,
        id,
        crate::store::now_ts(),
        &Default::default(),
    );
}

/// Team client side: one round on the domain of `dom` against `peer` (the Hub's device). Same argument
/// order as [`run_round`]. No ring epilogue (`screen_pending`, checkpoint driver), no pair state.
pub fn run_round_in<L: SyncLink>(
    conn: &mut L,
    store: &LauncherStore,
    id: &DeviceIdentity,
    peer: &DeviceId,
    dom: &RoundDomain<'_>,
) -> Result<RoundSummary> {
    let mut sum = RoundSummary {
        peer: peer.clone(),
        ..Default::default()
    };
    let mut seen = Some(peer.clone());
    let res = round(
        conn,
        store,
        id,
        Some(peer),
        true,
        &mut sum,
        &mut seen,
        Some(dom),
    );
    conclude(res, sum, Some(peer))
}

/// Team server side (the Hub, `team-serve`): answer one round from any member of the domain. Never the
/// notify wrapper, never the ring epilogue.
pub fn run_sync_serve_in<L: SyncLink>(
    store: &LauncherStore,
    id: &DeviceIdentity,
    conn: &mut L,
    dom: &RoundDomain<'_>,
) -> Result<RoundSummary> {
    let mut sum = RoundSummary::default();
    let mut seen = None;
    let res = round(conn, store, id, None, false, &mut sum, &mut seen, Some(dom));
    conclude(res, sum, seen.as_ref())
}

#[cfg(test)]
pub(crate) mod tests;
