//! Test world for the authority tests: one in-memory team database (a roster or a share) plus the actors that
//! sign into it. Ops are built and signed by hand exactly like `append_local_on` does (build the `Op` with a zero
//! signature, then `id.sign(&op.canonical_bytes())`), stored as `pending / 'team-unsettled'` (what P's
//! `ingest_capped` writes), and settled by ONE `authority::settle` per `feed`, whose transitions are written back
//! like `merge::team_transition` does (the `sync_pending_ops` row only for reason `tier`).
//!
//! The roster uses `LauncherStore::open_in_memory()`, then `migrate_team` on its connection, then the three
//! `sync_meta` rows `domain`, `domain_kind` and `team` (BLOB text). Nothing here touches the network, the disk or
//! a clock: timestamps and `received_at` come from counters.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use sshub_sync_proto::oplog::{DeviceId, Op, OpBody};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::{uid_hex, Uid};

use crate::store::LauncherStore;
use crate::sync::crypto::{DeviceIdentity, DevicePublic, ALG_CURRENT};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::canonical::kind_column;
use crate::team::authority::{self, Transition};
use crate::team::roster::{self, MemberState};
use crate::team::{migrate_team, presets, projection};

/// The `received_at` every harness row gets (a local arrival time, never read by the authority function).
pub(crate) const RECEIVED_AT: i64 = 1_700_000_000;

static COUNTER: AtomicU64 = AtomicU64::new(1);

/// A fresh nonce per call, fixed for that call: the counter in the first 8 bytes, a tag in the rest.
fn nonce() -> [u8; 16] {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&n.to_be_bytes());
    b[8..].copy_from_slice(b"sshub-th");
    b
}

/// A person's device: a name and a fresh identity.
pub(crate) struct Actor {
    pub name: String,
    pub id: DeviceIdentity,
}

impl Actor {
    pub fn new(name: &str) -> Actor {
        Actor {
            name: name.to_string(),
            id: DeviceIdentity::generate(),
        }
    }

    pub fn device(&self) -> DeviceId {
        self.id.public().device_id()
    }

    pub fn public(&self) -> DevicePublic {
        self.id.public()
    }
}

/// One team database and the per-device chain bookkeeping that builds the next op of a device.
pub(crate) struct W {
    pub store: LauncherStore,
    pub kind: DomainKind,
    pub domain: DomainId,
    pub team: TeamId,
    /// The relay (Hub) device of this domain: carried by `TeamCreate` and `ShareCreate`.
    pub relay: DevicePublic,
    /// Next-op bookkeeping: per device the last built `(seq, hash)`.
    chains: HashMap<DeviceId, (u64, [u8; 32])>,
    /// Highest lamport built so far; the next op gets `lamport + 1`.
    lamport: u64,
    /// Timestamp counter: every built op is 10 seconds after the previous one.
    clock: i64,
}

pub(crate) fn subject_of(body: &OpBody) -> Option<String> {
    match body {
        OpBody::HostUpsert { host_uid: u, .. }
        | OpBody::HostDelete { host_uid: u }
        | OpBody::GroupUpsert { group_uid: u, .. }
        | OpBody::GroupDelete { group_uid: u }
        | OpBody::IdentityUpsert {
            identity_uid: u, ..
        }
        | OpBody::IdentityDelete { identity_uid: u } => Some(uid_hex(u)),
        _ => None,
    }
}

/// Store `op` as `pending / 'team-unsettled'` (the only row `ingest_capped` writes in a team domain) and move
/// the chain head. An op that is already stored is left alone.
pub(crate) fn insert_pending(c: &Connection, op: &Op) -> Result<[u8; 32]> {
    let hash = op.hash();
    c.execute(
        "INSERT OR IGNORE INTO sync_ops (op_hash, device_id, seq, lamport, prev_hash, epoch, canonical, signature,
             kind, subject, timestamp, state, reason, local, received_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'pending', 'team-unsettled', 0, ?12)",
        params![
            &hash[..],
            op.device_id,
            op.seq as i64,
            op.lamport as i64,
            &op.prev_hash[..],
            op.epoch as i64,
            op.canonical_bytes(),
            &op.signature[..],
            kind_column(&op.body),
            subject_of(&op.body),
            op.timestamp,
            RECEIVED_AT,
        ],
    )?;
    c.execute(
        "INSERT INTO sync_chain_heads (device_id, seq, op_hash, lamport) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(device_id) DO UPDATE SET seq = excluded.seq, op_hash = excluded.op_hash,
             lamport = excluded.lamport WHERE excluded.seq > sync_chain_heads.seq",
        params![op.device_id, op.seq as i64, &hash[..], op.lamport as i64],
    )?;
    Ok(hash)
}

/// Write the transitions of a settle back (what `merge::team_transition` does): the state and reason, and the
/// `sync_pending_ops` row only for reason `tier`.
pub(crate) fn apply_transitions(c: &Connection, ts: &[Transition]) -> Result<()> {
    for t in ts {
        c.execute(
            "UPDATE sync_ops SET state = ?1, reason = ?2 WHERE op_hash = ?3",
            params![t.to.as_str(), t.reason, &t.op[..]],
        )?;
        c.execute(
            "DELETE FROM sync_pending_ops WHERE op_hash = ?1",
            params![&t.op[..]],
        )?;
        if t.reason.as_deref() == Some("tier") {
            c.execute(
                "INSERT OR REPLACE INTO sync_pending_ops (op_hash, device_id, entity_kind, entity_uid, reason, received_at)
                 SELECT op_hash, device_id, NULL, NULL, 'tier', received_at FROM sync_ops WHERE op_hash = ?1",
                params![&t.op[..]],
            )?;
        }
    }
    Ok(())
}

fn new_store(kind: DomainKind, domain: DomainId, team: TeamId) -> LauncherStore {
    let store = LauncherStore::open_in_memory().expect("in-memory store");
    let kind_s = match kind {
        DomainKind::Roster => "roster",
        DomainKind::Share => "share",
        DomainKind::Personal => panic!("a team database is a roster or a share"),
    };
    store
        .with_conn(|c| {
            migrate_team::migrate_team(c)?;
            for (k, v) in [
                ("domain", domain.hex()),
                ("domain_kind", kind_s.to_string()),
                ("team", team.hex()),
            ] {
                c.execute(
                    "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
                    params![k, v.as_bytes()],
                )?;
            }
            Ok(())
        })
        .expect("team tables and sync_meta");
    store
}

impl W {
    fn fresh(kind: DomainKind, domain: DomainId, team: TeamId, relay: DevicePublic) -> W {
        W {
            store: new_store(kind, domain, team),
            kind,
            domain,
            team,
            relay,
            chains: HashMap::new(),
            lamport: 0,
            clock: 1_700_000_000,
        }
    }

    fn make_roster(preset: Preset, k: u8) -> (W, Actor) {
        let owner = Actor::new("owner");
        let relay = DeviceIdentity::generate().public();
        let n = nonce();
        let team = ids::team_id(&owner.public().ed25519_pub, &n);
        let mut w = W::fresh(DomainKind::Roster, team, team, relay.clone());
        let member = ids::member_id(&team, &owner.public().ed25519_pub);
        let create = w.op(
            &owner,
            TeamOp::TeamCreate {
                team,
                nonce: n,
                name: "team".to_string(),
                preset,
                k,
                min_format: 1,
                owner: Dev {
                    member,
                    device: owner.public(),
                    name: owner.name.clone(),
                },
                relay,
                hub: HubRef {
                    address: "hub.test:22".to_string(),
                    ssh_fp: [7u8; 32],
                    generation: 1,
                    prev: None,
                },
            },
        );
        w.feed_one(&create);
        (w, owner)
    }

    /// A roster whose `TeamCreate` (owner device and relay device generated, team id derived from the owner
    /// key and a per-call nonce) is fed and settled; `k` comes from `presets::defaults`.
    pub fn roster(preset: Preset) -> (W, Actor) {
        W::make_roster(preset, presets::defaults(preset).0)
    }

    /// Like `roster` with an explicit ceiling `k` (preset `Company` for `k >= 2`, `Small` otherwise).
    pub fn roster_k(k: u8) -> (W, Actor) {
        W::make_roster(
            if k >= 2 {
                Preset::Company
            } else {
                Preset::Small
            },
            k,
        )
    }

    /// A share database of the same team whose seq 1 is the creator's `ShareCreate` (id derived from the team
    /// id and a fresh nonce); the creator is the share admin. The relay is the roster's relay.
    pub fn share_of(roster: &W, creator: &Actor) -> W {
        let n = nonce();
        let share = ids::share_id(&roster.team, &n);
        let mut w = W::fresh(DomainKind::Share, share, roster.team, roster.relay.clone());
        // what `open_share` writes from the roster's applied `ShareCreate`
        w.store
            .with_conn(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO sync_meta (key, value) VALUES ('share_creator', ?1)",
                    params![creator.device().as_bytes()],
                )?;
                Ok(())
            })
            .expect("share_creator meta");
        let genesis = w.op(
            creator,
            TeamOp::ShareCreate {
                share,
                nonce: n,
                name: "space".to_string(),
                creds: CredsMode::None,
                relay: roster.relay.clone(),
                creator: Dev {
                    member: roster.member_of(creator),
                    device: creator.public(),
                    name: creator.name.clone(),
                },
                basis: roster.grant(creator),
            },
        );
        w.feed_one(&genesis);
        w
    }

    pub fn actor(&self, name: &str) -> Actor {
        Actor::new(name)
    }

    // ---- building ----------------------------------------------------------------------------------

    fn sign(
        &self,
        who: &Actor,
        seq: u64,
        lamport: u64,
        prev: [u8; 32],
        body: OpBody,
        domain: Option<[u8; 8]>,
    ) -> Op {
        let mut op = Op {
            device_id: who.device(),
            seq,
            lamport,
            prev_hash: prev,
            timestamp: self.clock,
            epoch: 0,
            domain,
            alg: ALG_CURRENT,
            body,
            signature: [0u8; 64],
        };
        op.signature = who.id.sign(&op.canonical_bytes());
        op
    }

    /// The seq and prev hash the next op of `who` gets.
    pub fn next_of(&self, who: &Actor) -> (u64, [u8; 32]) {
        match self.chains.get(&who.device()) {
            Some((s, h)) => (s + 1, *h),
            None => (1, [0u8; 32]),
        }
    }

    /// The uid a host, group or identity created by `who` in its NEXT op derives (design 4.2).
    pub fn new_uid(&self, who: &Actor) -> Uid {
        ids::creator_uid(&who.device(), self.next_of(who).0).expect("device id is hex")
    }

    fn build(
        &mut self,
        who: &Actor,
        body: OpBody,
        domain: Option<[u8; 8]>,
        lamport: Option<u64>,
    ) -> Op {
        let (seq, prev) = self.next_of(who);
        let lamport = lamport.unwrap_or(self.lamport + 1);
        self.lamport = self.lamport.max(lamport);
        self.clock += 10;
        let op = self.sign(who, seq, lamport, prev, body, domain);
        self.chains.insert(who.device(), (seq, op.hash()));
        op
    }

    /// Build and sign the NEXT op of `who` (seq, prev hash, lamport = max + 1, counter timestamp, epoch 0,
    /// this domain stamped). The bookkeeping advances; the op is NOT stored.
    pub fn op(&mut self, who: &Actor, body: TeamOp) -> Op {
        self.op_body(who, OpBody::Team(body))
    }

    /// `op` for any body (host, group and identity content).
    pub fn op_body(&mut self, who: &Actor, body: OpBody) -> Op {
        let d = Some(self.domain.0);
        self.build(who, body, d, None)
    }

    /// `op_body` with an explicit `op.domain` (`None` leaves it out of the signed bytes).
    pub fn op_in_domain(&mut self, who: &Actor, body: OpBody, domain: Option<[u8; 8]>) -> Op {
        self.build(who, body, domain, None)
    }

    /// `op_body` with an explicit lamport (a backdated or inflated one); the chain advances as usual.
    pub fn op_with_lamport(&mut self, who: &Actor, body: OpBody, lamport: u64) -> Op {
        let d = Some(self.domain.0);
        self.build(who, body, d, Some(lamport))
    }

    /// Explicit seq, lamport and prev hash, no bookkeeping (chains that skip, restart or fork).
    pub fn op_forged(
        &mut self,
        who: &Actor,
        seq: u64,
        lamport: u64,
        prev: [u8; 32],
        body: OpBody,
    ) -> Op {
        self.clock += 10;
        self.sign(who, seq, lamport, prev, body, Some(self.domain.0))
    }

    // ---- storing and settling ---------------------------------------------------------------------

    /// Store every op as `pending / 'team-unsettled'`, then run ONE settle for the whole slice and write its
    /// transitions back.
    pub fn feed(&mut self, ops: &[Op]) {
        let (kind, domain) = (self.kind, self.domain);
        self.store
            .with_conn(|c| {
                for op in ops {
                    insert_pending(c, op)?;
                }
                let ts = authority::settle(c, kind, domain)?;
                apply_transitions(c, &ts)
            })
            .expect("feed and settle");
    }

    pub fn feed_one(&mut self, op: &Op) {
        self.feed(std::slice::from_ref(op));
    }

    /// Run a settle on what is stored (after a test changed a local table or a row) and write the
    /// transitions back; returns how many rows changed.
    pub fn settle_now(&mut self) -> usize {
        let (kind, domain) = (self.kind, self.domain);
        self.store
            .with_conn(|c| {
                let ts = authority::settle(c, kind, domain)?;
                apply_transitions(c, &ts)?;
                Ok(ts.len())
            })
            .expect("settle")
    }

    /// A human's decision on a stored op: `Approved` or `Rejected` (no settle).
    pub fn decide(&mut self, op: &Op, approve: bool) {
        let h = op.hash();
        self.store
            .with_conn(|c| {
                c.execute(
                    "UPDATE sync_ops SET state = ?1, reason = NULL WHERE op_hash = ?2",
                    params![if approve { "approved" } else { "rejected" }, &h[..]],
                )?;
                c.execute(
                    "DELETE FROM sync_pending_ops WHERE op_hash = ?1",
                    params![&h[..]],
                )?;
                Ok(())
            })
            .expect("decide");
    }

    /// Fork evidence for `device` at `seq` (a local table); the next settle voids the device's ops from `seq`.
    pub fn add_fork(&mut self, device: &DeviceId, seq: u64, op_a: &Op, op_b: &Op) {
        let (a, b) = (op_a.hash(), op_b.hash());
        self.store
            .with_conn(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO team_forks (device_id, seq, op_a, op_b) VALUES (?1, ?2, ?3, ?4)",
                    params![device, seq as i64, &a[..], &b[..]],
                )?;
                Ok(())
            })
            .expect("fork evidence");
    }

    // ---- reading ----------------------------------------------------------------------------------

    /// `(state, reason)` of a stored op, from `sync_ops`.
    pub fn state(&self, op: &Op) -> (String, Option<String>) {
        let h = op.hash();
        self.store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT state, reason FROM sync_ops WHERE op_hash = ?1",
                    [&h[..]],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )?)
            })
            .expect("the op is stored")
    }

    /// State `applied` or `approved`.
    pub fn applied(&self, op: &Op) -> bool {
        matches!(self.state(op).0.as_str(), "applied" | "approved")
    }

    /// The reason without the `team-void:` prefix when the op is void.
    pub fn void_code(&self, op: &Op) -> Option<String> {
        match self.state(op) {
            (s, Some(r)) if s == "void" => {
                Some(r.strip_prefix("team-void:").unwrap_or(&r).to_string())
            }
            _ => None,
        }
    }

    /// The device's current grant in this database (`roster::my_grant`), `None` when it has none (a
    /// non-member, or its add op is void or held).
    pub fn try_grant(&self, who: &Actor) -> Option<GrantRef> {
        let d = who.device();
        self.store
            .with_conn(|c| Ok(roster::my_grant(c, &d).ok()))
            .expect("read grant")
    }

    /// `try_grant`, or a grant that resolves to nothing (`op` = 0xEE bytes) for a device without one, so a
    /// non-member can still sign an op whose `basis` the log cannot resolve.
    pub fn grant(&self, who: &Actor) -> GrantRef {
        self.try_grant(who).unwrap_or(GrantRef {
            op: [0xEE; 32],
            device: who.device(),
        })
    }

    pub fn chain_len(&self, who: &Actor) -> u32 {
        let g = self.grant(who);
        self.store
            .with_conn(|c| authority::chain_len(c, &g))
            .expect("chain_len")
            .expect("the grant is valid")
    }

    pub fn member_of(&self, who: &Actor) -> MemberId {
        let d = who.device();
        let found: Option<Vec<u8>> = self
            .store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT member_id FROM team_members WHERE device_id = ?1 LIMIT 1",
                    [&d],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .expect("read member");
        match found {
            Some(b) => DomainId(b.try_into().expect("8 byte member id")),
            None => ids::member_id(&self.team, &who.public().ed25519_pub),
        }
    }

    pub fn hash(&self) -> [u8; 32] {
        self.store
            .with_conn(projection::team_projection_hash)
            .expect("projection hash")
    }

    /// Every stored op, sorted by hash.
    pub fn all_ops(&self) -> Vec<Op> {
        self.store
            .with_conn(|c| {
                let mut s =
                    c.prepare("SELECT canonical, signature FROM sync_ops ORDER BY op_hash")?;
                let rows = s.query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (canonical, sig) = row?;
                    let sig: [u8; 64] = sig
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("signature length"))?;
                    out.push(Op::from_canonical(&canonical, sig)?);
                }
                Ok(out)
            })
            .expect("read ops")
    }

    /// A fresh world with the same domain, team, kind and relay, fed `order` in slices of `chunk` (one settle
    /// per slice).
    /// A `sync_meta` row (what `open_share` and the engine write for the share authority's local inputs).
    pub fn set_meta(&self, key: &str, value: &[u8]) {
        self.store
            .with_conn(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO sync_meta (key, value) VALUES (?1, ?2)",
                    params![key, value],
                )?;
                Ok(())
            })
            .expect("set meta");
    }

    pub fn replay(&self, order: &[Op], chunk: usize) -> W {
        let mut w = W::fresh(self.kind, self.domain, self.team, self.relay.clone());
        w.lamport = self.lamport;
        w.clock = self.clock;
        w.chains = self.chains.clone();
        for key in ["share_creator", "share_roster_devices"] {
            let v: Option<Vec<u8>> = self
                .store
                .with_conn(|c| {
                    Ok(
                        c.query_row("SELECT value FROM sync_meta WHERE key = ?1", [key], |r| {
                            r.get(0)
                        })
                        .optional()?,
                    )
                })
                .expect("read meta");
            if let Some(v) = v {
                w.set_meta(key, &v);
            }
        }
        for part in order.chunks(chunk.max(1)) {
            w.feed(part);
        }
        w
    }

    // ---- verbs -------------------------------------------------------------------------------------

    /// `MemberAdd` (roster) or a one-member `ShareMemberAdd` (share) of `who`'s device by `by`, basis = `by`'s
    /// grant; built and fed.
    pub fn add_member(&mut self, by: &Actor, who: &Actor, role: Role) -> Op {
        let basis = self.grant(by);
        let member = ids::member_id(&self.team, &who.public().ed25519_pub);
        let body = match self.kind {
            DomainKind::Share => TeamOp::ShareMemberAdd {
                share: self.domain,
                members: vec![ShareMember {
                    member,
                    device: who.public(),
                    name: who.name.clone(),
                    role,
                    invite: None,
                }],
                history: HistoryMode::Full,
                baseline: [0u8; 32],
                rotate: None,
                pending_rewrap: Vec::new(),
                history_links: Vec::new(),
                grants: Vec::new(),
                basis,
            },
            _ => TeamOp::MemberAdd {
                member,
                device: who.public(),
                name: who.name.clone(),
                role,
                invite: None,
                spaces: Vec::new(),
                basis,
            },
        };
        let op = self.op(by, body);
        self.feed_one(&op);
        op
    }

    /// `MemberDeviceAdd` (not via recovery) of `new_device` into the member of `member_of`, signed by `by`.
    pub fn add_device(&mut self, by: &Actor, new_device: &Actor, member_of: &Actor) -> Op {
        let member = self.member_of(member_of);
        let basis = self.grant(by);
        let op = self.op(
            by,
            TeamOp::MemberDeviceAdd {
                member,
                device: new_device.public(),
                name: new_device.name.clone(),
                via_recovery: false,
                basis,
            },
        );
        self.feed_one(&op);
        op
    }

    /// The `Cut` of every not yet cut device of `member` from this store (`roster::build_cut`), signed for
    /// `by`. `last_seq` overrides the cut point of every device (the head hash is then looked up at that seq).
    pub fn cuts_of_member(&self, by: &Actor, member: &MemberId, last_seq: Option<u64>) -> Vec<Cut> {
        let devices: Vec<DeviceId> = roster::members(&self.store)
            .expect("members")
            .into_iter()
            .filter(|r| r.member == *member && r.state != MemberState::Cut)
            .map(|r| r.device)
            .collect();
        devices
            .iter()
            .map(|d| {
                let mut cut = roster::build_cut(&self.store, &by.id, d, false).expect("build_cut");
                if let Some(s) = last_seq {
                    cut.last_seq = s;
                    cut.last_hash = self
                        .store
                        .with_conn(|c| {
                            Ok(c.query_row(
                                "SELECT op_hash FROM sync_ops WHERE device_id = ?1 AND seq = ?2",
                                params![d, s as i64],
                                |r| r.get::<_, Vec<u8>>(0),
                            )
                            .optional()?)
                        })
                        .expect("read head")
                        .map(|h| h.try_into().expect("32 byte hash"))
                        .unwrap_or([0u8; 32]);
                }
                cut
            })
            .collect()
    }

    /// `MemberRemove` (roster) or `ShareMemberRemove` (share) of the whole member of `target`, one `Cut` per
    /// device from this store (`roster::build_cut`), basis = `by`'s grant. Built, NOT fed.
    pub fn cut_member(&mut self, by: &Actor, target: &Actor) -> Op {
        self.cut_member_at(by, target, None)
    }

    /// `cut_member` with every cut point forced to `last_seq`.
    pub fn cut_member_at(&mut self, by: &Actor, target: &Actor, last_seq: Option<u64>) -> Op {
        let member = self.member_of(target);
        let cuts = self.cuts_of_member(by, &member, last_seq);
        let basis = self.grant(by);
        let body = match self.kind {
            DomainKind::Share => TeamOp::ShareMemberRemove {
                share: self.domain,
                member,
                cuts,
                basis,
            },
            _ => TeamOp::MemberRemove {
                member,
                cuts,
                basis,
            },
        };
        self.op(by, body)
    }
}
