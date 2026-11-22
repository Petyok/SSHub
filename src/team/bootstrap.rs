//! Hub bootstrap: `team-hub init`, the claim string, the claim door (`team-claim-serve`), genesis once,
//! the restore door, `export_roster`, the host key pin, and `team_create` (plan 3.8b, 3.14 item 7.1).
//!
//! Claim door frames (JSON, `"t"` tagged, `ClaimMsg`):
//! ```text
//! Hub -> creator   hello   { relay }            the Hub device public (its id must equal the claim's hub_device)
//! creator -> Hub   push    { code, ops, more }   one or more frames; `more` on all but the last
//! Hub -> creator   accepted | bye { reason }
//! ```
//! Normal door: exactly one op, the `TeamCreate`, signed by its owner and naming this Hub as relay. Restore
//! door: a roster chain that ingests without a rejection and contains the `TeamCreate` whose hash is the
//! genesis stored by `team-hub init --restore --genesis` (`claim.genesis`; the pusher never names it).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::sync::oplog::DeviceId;
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sshub_sync_proto::team::{CredsMode, DomainId, HubRef, MemberId, Preset, TeamId, TeamOp};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::{DeviceIdentity, DevicePublic};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{IngestOutcome, Op, OpBody};
use crate::sync::protocol::SyncLink;
use crate::sync::wire::SignedOpBytes;
use crate::team::{agent, authkeys, client, domain, presets, roster};

const CLAIM_PREFIX: &str = "sshub-claim:1:";
/// Said by the Hub on a closed door; the client maps it to the refusal of 3.14 item 5.1.
pub(crate) const DOOR_CLOSED: &str = "Can't claim: this Hub is already set up.";
const RESTORE_OTHER_GENESIS: &str =
    "Can't restore: this roster does not start from the genesis this Hub was told to expect.";
const WRONG_CODE: &str = "Can't claim: the claim string is not valid for this Hub.";
/// Ops per push frame (a `TeamCreate` is about 4 KiB, the frame cap is 1 MiB).
const OPS_PER_FRAME: usize = 100;
/// A restore chain is a roster, never a content log.
const MAX_RESTORE_OPS: usize = 20_000;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClaimString {
    pub hub: String,
    pub hub_fp: [u8; 32],
    pub hub_device: DeviceId,
    pub hub_pub: DevicePublic,
    pub ssh_seed: [u8; 32],
    pub code: [u8; 32],
    /// Set only by `init --restore --genesis`: the roster the restore door accepts.
    pub genesis: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimJson {
    hub: String,
    hub_fp: String,
    hub_device: String,
    hub_pub: WireDev,
    ssh_seed: String,
    code: String,
    genesis: Option<String>,
}

/// Exactly `2 * N` lowercase hex chars (the one hex reader of the join strings).
pub(crate) fn hex_fixed<const N: usize>(s: &str, what: &str) -> Result<[u8; N]> {
    let ok = s.len() == 2 * N
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    ensure!(ok, "{what} is not {} lowercase hex characters", 2 * N);
    let v = hex::decode(s).with_context(|| what.to_string())?;
    Ok(v.try_into().expect("length checked"))
}

/// `host:port` or `[v6]:port`: the host without brackets and the port.
pub(crate) fn split_addr(addr: &str) -> Result<(String, u16)> {
    ensure!(
        !addr.chars().any(|c| c.is_control() || c.is_whitespace()),
        "the Hub address has spaces or control characters"
    );
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("the Hub address must look like host:port"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ensure!(!host.is_empty(), "the Hub address has no host");
    let port: u16 = port
        .parse()
        .map_err(|_| anyhow!("the Hub port is not a number"))?;
    ensure!(port != 0, "the Hub port is 0");
    Ok((host.to_string(), port))
}

pub fn claim_encode(c: &ClaimString) -> String {
    let j = ClaimJson {
        hub: c.hub.clone(),
        hub_fp: hex::encode(c.hub_fp),
        hub_device: c.hub_device.clone(),
        hub_pub: (&c.hub_pub).into(),
        ssh_seed: hex::encode(c.ssh_seed),
        code: hex::encode(c.code),
        genesis: c.genesis.map(hex::encode),
    };
    let body = serde_json::to_vec(&j).expect("plain strings serialise");
    format!("{CLAIM_PREFIX}{}", URL_SAFE_NO_PAD.encode(body))
}

pub fn claim_parse(s: &str) -> Result<ClaimString> {
    let b64 = s
        .trim()
        .strip_prefix(CLAIM_PREFIX)
        .ok_or_else(|| anyhow!("not a claim string (it starts with {CLAIM_PREFIX})"))?;
    let raw = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|_| anyhow!("the claim string is damaged"))?;
    let j: ClaimJson =
        serde_json::from_slice(&raw).map_err(|_| anyhow!("the claim string is damaged"))?;
    split_addr(&j.hub)?;
    DomainId::parse(&j.hub_device).map_err(|e| anyhow!("hub_device: {e}"))?;
    let hub_pub: DevicePublic = j.hub_pub.into();
    hub_pub.validate()?;
    ensure!(
        hub_pub.device_id() == j.hub_device,
        "the claim string is damaged: hub_device is not the device id of hub_pub"
    );
    let c = ClaimString {
        hub_fp: hex_fixed(&j.hub_fp, "hub_fp")?,
        ssh_seed: hex_fixed(&j.ssh_seed, "ssh_seed")?,
        code: hex_fixed(&j.code, "code")?,
        genesis: j
            .genesis
            .as_deref()
            .map(|g| hex_fixed(g, "genesis"))
            .transpose()?,
        hub: j.hub,
        hub_device: j.hub_device,
        hub_pub,
    };
    ensure!(
        claim_encode(&c) == s.trim(),
        "the claim string is not in canonical form"
    );
    Ok(c)
}

// ---- framing shared with join.rs ----

pub(crate) fn send_msg<L: SyncLink, T: Serialize>(l: &mut L, m: &T) -> Result<()> {
    l.send(&serde_json::to_value(m)?)
}

pub(crate) fn recv_msg<L: SyncLink, T: DeserializeOwned>(l: &mut L) -> Result<T> {
    Ok(serde_json::from_value(l.recv()?)?)
}

/// The first frame a client waits for (carries the connect-to-hello deadline on a real connection).
pub(crate) fn recv_first_msg<L: SyncLink, T: DeserializeOwned>(l: &mut L) -> Result<T> {
    Ok(serde_json::from_value(l.recv_first()?)?)
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct WireOp {
    #[serde(with = "sshub_sync_proto::serde_hex::b64")]
    pub c: Vec<u8>,
    #[serde(with = "sshub_sync_proto::serde_hex::hex64")]
    pub s: [u8; 64],
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct WireDev {
    #[serde(with = "sshub_sync_proto::serde_hex::hex32")]
    pub ed25519_pub: [u8; 32],
    #[serde(with = "sshub_sync_proto::serde_hex::hex32")]
    pub x25519_pub: [u8; 32],
    #[serde(with = "sshub_sync_proto::serde_hex::b64")]
    pub mlkem_pub: Vec<u8>,
}

impl From<&DevicePublic> for WireDev {
    fn from(p: &DevicePublic) -> Self {
        Self {
            ed25519_pub: p.ed25519_pub,
            x25519_pub: p.x25519_pub,
            mlkem_pub: p.mlkem_pub.clone(),
        }
    }
}

impl From<WireDev> for DevicePublic {
    fn from(w: WireDev) -> Self {
        Self {
            ed25519_pub: w.ed25519_pub,
            x25519_pub: w.x25519_pub,
            mlkem_pub: w.mlkem_pub,
        }
    }
}

pub(crate) fn to_wire(ops: &[SignedOpBytes]) -> Vec<WireOp> {
    ops.iter()
        .map(|(c, s)| WireOp {
            c: c.clone(),
            s: *s,
        })
        .collect()
}

pub(crate) fn from_wire(ops: &[WireOp]) -> Result<Vec<Op>> {
    ops.iter().map(|w| Op::from_canonical(&w.c, w.s)).collect()
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ClaimMsg {
    Hello {
        relay: WireDev,
    },
    Push {
        #[serde(with = "sshub_sync_proto::serde_hex::hex32")]
        code: [u8; 32],
        ops: Vec<WireOp>,
        more: bool,
    },
    /// The roster door: the Hub's chain, in chunks.
    Roster {
        ops: Vec<WireOp>,
        more: bool,
    },
    Accepted,
    Bye {
        reason: String,
    },
}

/// The Hub's half of the roster door: every roster op as signed bytes, `OPS_PER_FRAME` per frame.
pub(crate) fn roster_door_serve<L: SyncLink>(store: &LauncherStore, link: &mut L) -> Result<()> {
    let ops: Vec<SignedOpBytes> = roster_ops(store)?
        .iter()
        .map(|o| (o.canonical_bytes(), o.signature))
        .collect();
    let wire = to_wire(&ops);
    let chunks: Vec<&[WireOp]> = wire.chunks(OPS_PER_FRAME).collect();
    let n = chunks.len();
    for (i, c) in chunks.into_iter().enumerate() {
        send_msg(
            link,
            &ClaimMsg::Roster {
                ops: c.to_vec(),
                more: i + 1 < n,
            },
        )?;
    }
    Ok(())
}

/// The client's half: the ops of the roster, unverified (the caller ingests them from the genesis).
pub(crate) fn roster_door_fetch<L: SyncLink>(link: &mut L) -> Result<Vec<Op>> {
    let mut all = Vec::new();
    let mut first = true;
    loop {
        let msg = if std::mem::take(&mut first) {
            recv_first_msg::<_, ClaimMsg>(link)?
        } else {
            recv_msg::<_, ClaimMsg>(link)?
        };
        match msg {
            ClaimMsg::Roster { ops, more } => {
                all.extend(from_wire(&ops)?);
                if !more {
                    return Ok(all);
                }
            }
            ClaimMsg::Bye { reason } => bail!("{reason}"),
            _ => bail!("unexpected answer from the Hub"),
        }
    }
}

// ---- files of the claim door ----

fn claim_hash_path(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("claim.hash")
}
fn claim_pub_path(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("claim.pub")
}
fn claim_restore_path(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("claim.restore")
}
fn claim_genesis_path(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("claim.genesis")
}
/// The genesis this Hub was told to expect by `init --restore --genesis`.
fn claim_genesis(paths: &ProfilePaths) -> Result<[u8; 32]> {
    let s = std::fs::read_to_string(claim_genesis_path(paths)).context("read claim.genesis")?;
    hex_fixed(s.trim(), "claim.genesis")
}
fn host_key_path(paths: &ProfilePaths) -> PathBuf {
    authkeys::hub_dir(paths).join("ssh-host-keys/ssh_host_ed25519_key")
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir)?;
    crate::secure_fs::restrict_dir(dir);
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    crate::secure_fs::restrict_file(&tmp);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn remove_if_present(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", p.display())),
    }
}

/// What the renderer needs to emit the claim line: absent once any roster op is stored.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ClaimDoorInfo {
    pub restore: bool,
    pub ssh_pub: [u8; 32],
}

pub(crate) fn claim_door_open(paths: &ProfilePaths) -> Result<Option<ClaimDoorInfo>> {
    if !claim_hash_path(paths).exists() || roster_ops_stored(paths)? {
        return Ok(None);
    }
    let pub_hex = std::fs::read_to_string(claim_pub_path(paths)).context("read claim.pub")?;
    Ok(Some(ClaimDoorInfo {
        restore: claim_restore_path(paths).exists(),
        ssh_pub: hex_fixed(pub_hex.trim(), "claim.pub")?,
    }))
}

fn claim_code_hash(paths: &ProfilePaths) -> Result<[u8; 32]> {
    let s = std::fs::read_to_string(claim_hash_path(paths)).context("read claim.hash")?;
    hex_fixed(s.trim(), "claim.hash")
}

/// True when any team on this volume holds a roster op (a genesis is stored).
pub(crate) fn roster_ops_stored(paths: &ProfilePaths) -> Result<bool> {
    for t in domain::teams(paths)? {
        let s = domain::open(paths, &t, &t, DomainKind::Roster)?;
        if !s.sync_chain_heads()?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---- Hub host key ----

fn ssh_keygen(args: &[&str]) -> Result<std::process::Output> {
    let out = Command::new("ssh-keygen")
        .args(args)
        .output()
        .context("run ssh-keygen (is openssh installed?)")?;
    ensure!(
        out.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out)
}

fn ensure_host_key(paths: &ProfilePaths) -> Result<()> {
    let key = host_key_path(paths);
    let dir = key.parent().context("host key path")?;
    std::fs::create_dir_all(dir)?;
    crate::secure_fs::restrict_dir(dir);
    let key_s = key.to_str().context("host key path is not UTF-8")?;
    if !key.exists() {
        ssh_keygen(&["-q", "-t", "ed25519", "-N", "", "-f", key_s])?;
    }
    let pubf = PathBuf::from(format!("{key_s}.pub"));
    if !pubf.exists() {
        let out = ssh_keygen(&["-y", "-f", key_s])?;
        std::fs::write(&pubf, out.stdout)?;
    }
    Ok(())
}

/// SHA-256 of the SSH host key blob (what `ssh-keygen -lf` prints, as hex).
pub(crate) fn host_key_fp(paths: &ProfilePaths) -> Result<[u8; 32]> {
    let p = format!("{}.pub", host_key_path(paths).display());
    let line = std::fs::read_to_string(&p).with_context(|| format!("read {p}"))?;
    let blob = line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("{p} is not an ssh public key"))?;
    Ok(Sha256::digest(STANDARD.decode(blob).context("host key blob")?).into())
}

fn open_hub_secrets(paths: &ProfilePaths) -> Box<dyn PasswordStore> {
    crate::credentials::open_ungated_for_profile(paths)
}

/// `team-hub init`: host key, Hub identity, claim key and code. Only SHA-256 of the code is stored.
/// `--restore` needs the roster's genesis hash (`genesis`); the claim door verifies the pushed chain
/// from it, so the hash lives in the claim string and in `claim.genesis`, never in the push frame.
pub fn hub_init(
    paths: &ProfilePaths,
    address: &str,
    restore: bool,
    genesis: Option<[u8; 32]>,
) -> Result<ClaimString> {
    hub_init_with(
        paths,
        address,
        restore,
        genesis,
        open_hub_secrets(paths).as_ref(),
    )
}

pub(crate) fn hub_init_with(
    paths: &ProfilePaths,
    address: &str,
    restore: bool,
    genesis: Option<[u8; 32]>,
    secrets: &dyn PasswordStore,
) -> Result<ClaimString> {
    ensure!(
        !roster_ops_stored(paths)?,
        "Can't initialise: this Hub already has a team."
    );
    let genesis = match (restore, genesis) {
        (true, None) => bail!("Can't initialise: --restore needs --genesis <hash>"),
        (true, g) => g,
        (false, _) => None,
    };
    split_addr(address)?;
    ensure_host_key(paths)?;
    let hub_id = domain::hub_identity(paths, secrets)?;
    let hub_pub = hub_id.public();
    let mut seed = [0u8; 32];
    let mut code = [0u8; 32];
    OsRng.fill_bytes(&mut seed);
    OsRng.fill_bytes(&mut code);
    let claim_pub = agent::identity_from_seed(&seed).public().ed25519_pub;
    write_private(&claim_pub_path(paths), hex::encode(claim_pub).as_bytes())?;
    write_private(
        &claim_hash_path(paths),
        hex::encode(Sha256::digest(code)).as_bytes(),
    )?;
    match genesis {
        Some(g) => {
            write_private(&claim_genesis_path(paths), hex::encode(g).as_bytes())?;
            write_private(&claim_restore_path(paths), b"")?;
        }
        None => {
            remove_if_present(&claim_genesis_path(paths))?;
            remove_if_present(&claim_restore_path(paths))?;
        }
    }
    authkeys::render(paths)?;
    Ok(ClaimString {
        hub: address.to_string(),
        hub_fp: host_key_fp(paths)?,
        hub_device: hub_pub.device_id(),
        hub_pub,
        ssh_seed: seed,
        code,
        genesis,
    })
}

// ---- host key pin ----

/// The per-team known_hosts line for the key in `scan` (ssh-keyscan output), or an error when the key's
/// fingerprint is not `expected_fp`. Pure, so the comparison is tested without a network.
pub(crate) fn pin_from_scan(scan: &str, addr: &str, expected_fp: &[u8; 32]) -> Result<String> {
    let (host, port) = split_addr(addr)?;
    for line in scan.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || f[1] != "ssh-ed25519" {
            continue;
        }
        let blob = STANDARD.decode(f[2]).context("scanned host key")?;
        ensure!(
            blob.len() == 51 && blob[..4] == [0, 0, 0, 11] && &blob[4..15] == b"ssh-ed25519",
            "the scanned key is not an ed25519 key"
        );
        let fp: [u8; 32] = Sha256::digest(&blob).into();
        ensure!(
            fp == *expected_fp,
            "the Hub's SSH key does not match the fingerprint in the string: someone may be impersonating the Hub. Nothing was written"
        );
        let name = if port == 22 {
            host
        } else {
            format!("[{host}]:{port}")
        };
        return Ok(format!("{name} ssh-ed25519 {}\n", f[2]));
    }
    bail!("the Hub at {addr} offered no ed25519 host key")
}

/// Scans the Hub, compares the fingerprint with `expected_fp` and only then writes the team's
/// `known_hosts`. A mismatch (or no answer) aborts and writes nothing.
pub fn pin_hub_host_key(addr: &str, expected_fp: &[u8; 32], known_hosts: &Path) -> Result<()> {
    let (host, port) = split_addr(addr)?;
    let out = Command::new("ssh-keyscan")
        .args(["-T", "5", "-t", "ed25519", "-p", &port.to_string(), &host])
        .output()
        .context("run ssh-keyscan (is openssh-client installed?)")?;
    pin_write(
        &String::from_utf8_lossy(&out.stdout),
        addr,
        expected_fp,
        known_hosts,
    )
}

/// Compares first, writes only on a match.
pub(crate) fn pin_write(
    scan: &str,
    addr: &str,
    expected_fp: &[u8; 32],
    known_hosts: &Path,
) -> Result<()> {
    let line = pin_from_scan(scan, addr, expected_fp)?;
    write_private(known_hosts, line.as_bytes())
}

// ---- roster export, genesis ----

/// Every op of the roster, causal order, as signed bytes (verifiable without trusting the exporter).
pub(crate) fn roster_ops(store: &LauncherStore) -> Result<Vec<Op>> {
    let mut all = Vec::new();
    for (device, _, _) in store.sync_chain_heads()? {
        let mut after = 0u64;
        loop {
            let tail = store.sync_chain_tail(&device, after)?;
            let Some(last) = tail.last() else { break };
            after = last.seq;
            all.extend(tail);
        }
    }
    all.sort_by(|a, b| (a.lamport, a.seq, &a.device_id).cmp(&(b.lamport, b.seq, &b.device_id)));
    Ok(all)
}

pub fn export_roster(paths: &ProfilePaths, team: &TeamId) -> Result<Vec<SignedOpBytes>> {
    let store = domain::open(paths, team, team, DomainKind::Roster)?;
    Ok(roster_ops(&store)?
        .iter()
        .map(|o| (o.canonical_bytes(), o.signature))
        .collect())
}

pub(crate) fn is_team_create(op: &Op) -> bool {
    matches!(op.body, OpBody::Team(TeamOp::TeamCreate { .. }))
}

/// Hash of the `TeamCreate` of this roster.
pub fn genesis_hash(store: &LauncherStore) -> Result<[u8; 32]> {
    roster_ops(store)?
        .iter()
        .find(|o| is_team_create(o))
        .map(Op::hash)
        .ok_or_else(|| anyhow!("this roster has no TeamCreate"))
}

/// Ingests `ops` (any order): rejections that only say a predecessor is missing are retried, any other
/// rejection fails the whole call. Used for the restore door and by the joiner.
pub(crate) fn ingest_ordered(store: &LauncherStore, mut ops: Vec<Op>) -> Result<()> {
    ops.sort_by(|a, b| (a.lamport, a.seq, &a.device_id).cmp(&(b.lamport, b.seq, &b.device_id)));
    for _ in 0..4 {
        let outcomes = store.sync_ingest_batch(ops.clone())?;
        let mut again = Vec::new();
        for (op, o) in ops.into_iter().zip(outcomes) {
            match o {
                IngestOutcome::Rejected(r) if r.starts_with("gap:") => again.push(op),
                IngestOutcome::Rejected(r) => {
                    bail!(
                        "the roster contains an op that was refused: {}",
                        crate::team::words::humanize(&r)
                    )
                }
                _ => {}
            }
        }
        if again.is_empty() {
            return Ok(());
        }
        ops = again;
    }
    bail!("the roster is missing ops it depends on")
}

fn remove_team_dir(paths: &ProfilePaths, team: &TeamId) {
    let _ = std::fs::remove_dir_all(domain::team_dir(paths, team));
}

fn eq_ct(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

// ---- Hub side of the claim door ----

fn refuse<L: SyncLink>(l: &mut L, reason: &str) -> Result<i32> {
    send_msg(
        l,
        &ClaimMsg::Bye {
            reason: reason.into(),
        },
    )?;
    Ok(1)
}

/// `team-claim-serve [--restore]`: accepts the first genesis (or, with `restore`, a verifying roster
/// chain) once, closes the door for good.
pub fn claim_serve(
    paths: &ProfilePaths,
    restore: bool,
    conn: &mut crate::sync::transport::Conn,
) -> Result<i32> {
    claim_serve_link(paths, restore, conn, open_hub_secrets(paths).as_ref())
}

pub(crate) fn claim_serve_link<L: SyncLink>(
    paths: &ProfilePaths,
    restore: bool,
    link: &mut L,
    secrets: &dyn PasswordStore,
) -> Result<i32> {
    match claim_door_open(paths)? {
        Some(d) if d.restore == restore => {}
        _ => return refuse(link, DOOR_CLOSED),
    }
    let hub_id = domain::hub_identity(paths, secrets)?;
    let hub_pub = hub_id.public();
    send_msg(
        link,
        &ClaimMsg::Hello {
            relay: (&hub_pub).into(),
        },
    )?;
    let want = claim_code_hash(paths)?;
    let mut wire = Vec::new();
    let genesis = if restore {
        Some(claim_genesis(paths)?)
    } else {
        None
    };
    loop {
        match recv_msg::<_, ClaimMsg>(link)? {
            ClaimMsg::Push { code, ops, more } => {
                // Constant time: the code is the one secret of the door.
                if !eq_ct(&Sha256::digest(code).into(), &want) {
                    return refuse(link, WRONG_CODE);
                }
                wire.extend(ops);
                let cap = if restore { MAX_RESTORE_OPS } else { 1 };
                if wire.len() > cap {
                    return refuse(link, "Can't claim: too many ops for this door.");
                }
                if !more {
                    break;
                }
            }
            ClaimMsg::Bye { .. } => return Ok(1),
            _ => return refuse(link, "Can't claim: unexpected frame."),
        }
    }
    let ops = match from_wire(&wire) {
        Ok(o) => o,
        Err(e) => return refuse(link, &format!("Can't claim: bad op: {e}")),
    };
    if genesis.is_some_and(|g| !ops.iter().any(|o| o.hash() == g)) {
        return refuse(link, RESTORE_OTHER_GENESIS);
    }
    match store_claimed(paths, restore, &hub_pub, genesis, ops) {
        Ok(()) => {
            authkeys::close_claim_door(paths)?;
            send_msg(link, &ClaimMsg::Accepted)?;
            Ok(0)
        }
        Err(e) => refuse(link, &format!("Can't claim: {e}")),
    }
}

/// Verifies and stores the claimed roster; on any failure nothing stays on the volume.
fn store_claimed(
    paths: &ProfilePaths,
    restore: bool,
    hub_pub: &DevicePublic,
    genesis: Option<[u8; 32]>,
    ops: Vec<Op>,
) -> Result<()> {
    let create = match genesis {
        Some(g) => ops.iter().find(|o| o.hash() == g),
        None => ops.first(),
    }
    .ok_or_else(|| anyhow!("the chain does not contain the genesis"))?;
    let OpBody::Team(TeamOp::TeamCreate {
        team,
        owner,
        relay,
        hub,
        ..
    }) = &create.body
    else {
        bail!("the genesis is not a TeamCreate");
    };
    let team = *team;
    if !restore {
        ensure!(ops.len() == 1, "the first claim is the TeamCreate alone");
        owner.device.validate()?;
        ensure!(
            create.device_id == owner.device.device_id()
                && create.verify(&owner.device.ed25519_pub),
            "the TeamCreate is not signed by its owner"
        );
        ensure!(
            relay.ed25519_pub == hub_pub.ed25519_pub,
            "the TeamCreate names another Hub as relay"
        );
        ensure!(
            hub.ssh_fp == host_key_fp(paths)?,
            "the TeamCreate pins another host key"
        );
    }
    let res = (|| -> Result<()> {
        let store = domain::open(paths, &team, &team, DomainKind::Roster)?;
        ensure!(
            store.sync_chain_heads()?.is_empty(),
            "this Hub already has a team"
        );
        ingest_ordered(&store, ops)?;
        let members = roster::members(&store)?;
        ensure!(
            members
                .iter()
                .any(|m| matches!(m.state, roster::MemberState::Active)),
            "the roster has no active member"
        );
        Ok(())
    })();
    if res.is_err() {
        remove_team_dir(paths, &team);
    }
    res
}

// ---- creator side ----

/// A `TransportError` text (`offline: <reason> | ssh stderr: <line> | exit <code>`) as a person can read
/// it: the reason and what ssh said, without the status prefix or the exit code of the child.
pub(crate) fn plain_transport(text: &str) -> String {
    let t = text
        .strip_prefix("offline: ")
        .or_else(|| text.strip_prefix("failed: "))
        .unwrap_or(text);
    let mut parts: Vec<String> = Vec::new();
    for p in t.split(" | ") {
        if p.starts_with("exit ") {
            continue;
        }
        parts.push(match p.strip_prefix("ssh stderr: ") {
            Some(s) => format!("ssh said: {s}"),
            None => p.to_string(),
        });
    }
    parts.join("; ")
}

/// The line for a joiner or admin whose connection to the Hub failed.
pub(crate) fn hub_unreachable(hub: &str, e: &crate::sync::client::TransportError) -> String {
    let (what, text) = match e {
        crate::sync::client::TransportError::Offline(_) => ("could not be reached", e.to_string()),
        crate::sync::client::TransportError::Failed(_) => ("closed the connection", e.to_string()),
    };
    format!("the Hub at {hub} {what} ({})", plain_transport(&text))
}

pub(crate) fn map_claim_error(hub: &str, e: anyhow::Error) -> anyhow::Error {
    let t = format!("{e:#}");
    let reason = if t.contains("already set up") {
        "this Hub already has a team".to_string()
    } else if t.contains("not valid for this Hub") {
        "the claim string is not valid for this Hub".to_string()
    } else if t.starts_with("offline: ") || t.starts_with("failed: ") {
        // A transport failure, never a verdict on the claim: ssh could not reach the Hub or was
        // refused at login (a spent claim has no key line left, which looks the same).
        let why = plain_transport(&t);
        if why.contains("Permission denied") {
            format!("the Hub at {hub} refused the claim's key ({why})")
        } else {
            format!("the Hub at {hub} could not be reached ({why})")
        }
    } else {
        t
    };
    anyhow!("Can't create the team: {reason}")
}

/// The creator's half of the claim door over any link: checks that the dialled Hub is the claim's Hub
/// (device id and full public keys), lets `build` make the ops, pushes them, waits for the Hub's verdict.
pub(crate) fn claim_client<L: SyncLink>(
    link: &mut L,
    claim: &ClaimString,
    build: impl FnOnce() -> Result<Vec<SignedOpBytes>>,
) -> Result<()> {
    let relay: DevicePublic = match recv_first_msg::<_, ClaimMsg>(link)? {
        ClaimMsg::Hello { relay } => relay.into(),
        ClaimMsg::Bye { reason } => bail!("{reason}"),
        _ => bail!("the Hub did not start with a hello"),
    };
    ensure!(
        relay.device_id() == claim.hub_device && relay == claim.hub_pub,
        "the claim string is not valid for this Hub"
    );
    let ops = build()?;
    let wire = to_wire(&ops);
    let chunks: Vec<&[WireOp]> = wire.chunks(OPS_PER_FRAME).collect();
    let n = chunks.len();
    for (i, c) in chunks.into_iter().enumerate() {
        send_msg(
            link,
            &ClaimMsg::Push {
                code: claim.code,
                ops: c.to_vec(),
                more: i + 1 < n,
            },
        )?;
    }
    match recv_msg::<_, ClaimMsg>(link)? {
        ClaimMsg::Accepted => Ok(()),
        ClaimMsg::Bye { reason } => bail!("{reason}"),
        _ => bail!("unexpected answer from the Hub"),
    }
}

/// Dials the claim door with the claim key (private agent), then runs [`claim_client`]. The team's
/// `known_hosts` must already hold the pinned Hub key. Also the door `hub-rekey` pushes a restore chain through.
pub(crate) fn claim_dial(
    paths: &ProfilePaths,
    team: &TeamId,
    claim: &ClaimString,
    build: impl FnOnce() -> Result<Vec<SignedOpBytes>>,
) -> Result<()> {
    let key = agent::identity_from_seed(&claim.ssh_seed);
    let known_hosts = domain::team_dir(paths, team).join("known_hosts");
    let cancel = Arc::new(AtomicBool::new(false));
    agent::with_key(&key, |env| {
        let argv = agent::hardened_argv(&claim.hub, env, &known_hosts, "claim");
        agent::run_ssh(argv, &cancel, crate::team::relay::join_limits(), |conn| {
            claim_client(conn, claim, build)
        })
        .map_err(|e| anyhow!("{e}"))
    })
}

/// Recovery on a machine without the team directory: derives the recovery device from the phrase,
/// pins the Hub key against `hub_fp`, pulls the roster over a roster-only round and keeps it only when
/// it starts from `genesis`. Leaves `<team_dir>/roster.db` and `known_hosts`, no team device key;
/// `use_phrase_with` then adds this machine. On any failure no team directory is left.
#[allow(clippy::too_many_arguments)]
pub fn recovery_attach(
    paths: &ProfilePaths,
    _store: &dyn PasswordStore,
    team: &TeamId,
    member: &MemberId,
    phrase: &[String],
    hub: &str,
    hub_fp: &[u8; 32],
    genesis: &[u8; 32],
) -> Result<()> {
    let dir = domain::team_dir(paths, team);
    ensure!(
        !dir.exists(),
        "Can't recover: this computer already has that team. Run sshub team forget {}",
        team.hex()
    );
    let res = (|| -> Result<()> {
        let id = crate::team::recovery::derive(team, member, phrase)?;
        std::fs::create_dir_all(&dir).context("create the team directory")?;
        let known_hosts = dir.join("known_hosts");
        pin_hub_host_key(hub, hub_fp, &known_hosts)?;
        let cancel = Arc::new(AtomicBool::new(false));
        agent::with_key(&id, |env| {
            recovery_attach_over(
                paths,
                team,
                hub,
                &known_hosts,
                genesis,
                &client::SshHub {
                    agent: env,
                    cancel: &cancel,
                },
            )
        })
    })();
    if let Err(e) = res {
        remove_team_dir(paths, team);
        return Err(anyhow!("Can't recover: {e:#}"));
    }
    Ok(())
}

pub(crate) fn recovery_attach_over(
    paths: &ProfilePaths,
    team: &TeamId,
    hub: &str,
    known_hosts: &Path,
    genesis: &[u8; 32],
    link: &dyn client::Hubward,
) -> Result<()> {
    let target = client::Target {
        addr: hub.to_string(),
        known_hosts: known_hosts.to_path_buf(),
    };
    // A machine with no roster cannot run a sync round (the round authenticates the Hub from the
    // roster), so the chain comes through the roster door and is verified from the genesis alone.
    let ops = std::cell::RefCell::new(Vec::new());
    link.fetch_roster(&target, team, &mut |conn| {
        *ops.borrow_mut() = roster_door_fetch(conn)?;
        Ok(())
    })
    .map_err(|e| anyhow!("{e}"))?;
    let ops = ops.into_inner();
    ensure!(
        ops.iter()
            .any(|o| o.hash() == *genesis && is_team_create(o)),
        "the Hub's roster does not start from the genesis you gave"
    );
    let store = domain::open(paths, team, team, DomainKind::Roster)?;
    ingest_ordered(&store, ops)?;
    ensure!(
        genesis_hash(&store).is_ok_and(|g| eq_ct(&g, genesis)),
        "the Hub's roster does not start from the genesis you gave"
    );
    ensure!(
        roster::members(&store)?
            .iter()
            .any(|m| matches!(m.state, roster::MemberState::Active)),
        "the roster has no active member"
    );
    Ok(())
}

/// team = H("sshub/team/id/v1" || owner ed25519 || nonce), first 8 bytes (contract 3.2).
pub(crate) fn team_id_of(owner: &[u8; 32], nonce: &[u8; 16]) -> TeamId {
    let mut h = blake3::Hasher::new();
    h.update(b"sshub/team/id/v1");
    h.update(owner);
    h.update(nonce);
    DomainId(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"))
}

pub(crate) fn valid_name(what: &str, name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty()
            && name.chars().count() <= 64
            && !name.chars().any(char::is_control),
        "{what} must be 1 to 64 characters without control characters"
    );
    ensure!(
        !name.contains('/') && !name.contains('@'),
        "names cannot contain / or @"
    );
    Ok(())
}

/// Writes a freshly generated team key where `domain::identity` will find it (same file and
/// credential entry as `load_or_init_identity_at`), because the team id derives from the key.
pub(crate) fn install_team_identity(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    id: &DeviceIdentity,
) -> Result<()> {
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let pass = hex::encode(raw);
    // Passphrase first: a key file without it could never be opened.
    store.set(&format!("team-key:{}", team.hex()), &pass)?;
    write_private(
        &domain::team_dir(paths, team).join("device.key"),
        &id.to_encrypted(&pass),
    )
}

/// member = H("sshub/team/member/v1" || team || first device ed25519), first 8 bytes (contract 3.2).
pub(crate) fn member_id_of(team: &TeamId, first_device_ed25519: &[u8; 32]) -> DomainId {
    let mut h = blake3::Hasher::new();
    h.update(b"sshub/team/member/v1");
    h.update(&team.0);
    h.update(first_device_ed25519);
    DomainId(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"))
}

/// The team format of the build that creates the team (`TeamCreate.min_format`, 3.15 item 3).
fn creating_format() -> u16 {
    crate::team::team_format()
}

/// Everything `team create` does locally for the genesis: the `TeamCreate` and the space "main".
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_genesis(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    id: &DeviceIdentity,
    name: &str,
    preset: Preset,
    nonce: [u8; 16],
    team: &TeamId,
    claim: &ClaimString,
) -> Result<(Op, sshub_sync_proto::team::ShareId)> {
    let me = id.public();
    let (k, _) = presets::defaults(preset);
    let member = member_id_of(team, &me.ed25519_pub);
    let roster_db = domain::open(paths, team, team, DomainKind::Roster)?;
    let op = roster::append(
        &roster_db,
        id,
        OpBody::Team(TeamOp::TeamCreate {
            team: *team,
            nonce,
            name: name.to_string(),
            preset,
            k,
            min_format: creating_format(),
            owner: sshub_sync_proto::team::Dev {
                member,
                device: me,
                name: crate::sync::runtime::device_name(),
            },
            relay: claim.hub_pub.clone(),
            hub: HubRef {
                address: claim.hub.clone(),
                ssh_fp: claim.hub_fp,
                generation: 0,
                prev: None,
            },
        }),
    )?;
    let share = roster::space_create(paths, store, team, "main", CredsMode::None)?;
    Ok((op, share))
}

/// `team create` (3.8b): pin the Hub key, build the genesis and the space "main", push the genesis
/// through the claim door. Any failure leaves no team directory and no credential entry behind.
pub fn team_create(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    name: &str,
    claim: &ClaimString,
    preset: Preset,
) -> Result<(TeamId, sshub_sync_proto::team::ShareId)> {
    valid_name("the team name", name).map_err(|e| anyhow!("Can't create the team: {e}"))?;
    let id = DeviceIdentity::generate();
    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);
    let team = team_id_of(&id.public().ed25519_pub, &nonce);
    let dir = domain::team_dir(paths, &team);
    ensure!(
        !dir.exists(),
        "Can't create the team: {} already exists",
        dir.display()
    );
    let mut share = None;
    let res = (|| -> Result<()> {
        install_team_identity(paths, store, &team, &id)?;
        pin_hub_host_key(&claim.hub, &claim.hub_fp, &dir.join("known_hosts"))
            .map_err(|e| anyhow!("Can't create the team: {e}"))?;
        claim_dial(paths, &team, claim, || {
            let (op, s) = build_genesis(paths, store, &id, name, preset, nonce, &team, claim)?;
            share = Some(s);
            Ok(vec![(op.canonical_bytes(), op.signature)])
        })
        .map_err(|e| map_claim_error(&claim.hub, e))
    })();
    match res {
        Ok(()) => Ok((team, share.context("the space was not created")?)),
        Err(e) => {
            remove_team_dir(paths, &team);
            let _ = store.delete(&format!("team-key:{}", team.hex()));
            Err(e)
        }
    }
}
