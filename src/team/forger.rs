//! Test-only op forger (feature `team-test-forger`, contract 3.14 item 6.1): signs an op with any device key and
//! optionally ingests it, so e2e scenarios can present the Hub and the authority with ops no honest client would produce.
//!
//! `sshub team-forge key --team T --out FILE` writes the team device key of this profile (0600).
//! `sshub team-forge sign SPEC.json [--out FILE] [--ingest]` signs the spec's op and prints
//! `{"canonical","signature","op_hash","device","seq"}`.
//! `sshub team-forge ingest-op FILE --team T --domain D` feeds such an object to the domain DB's `sync_ingest` and prints
//! `{"outcome","state","reason"}`; exit 0 for any outcome, 1 for an unreadable file, unknown team or domain or other error.
//!
//! `seen SPEC.json [--out FILE]` prints the signed `WireSeen` (plan 3.4, via `seen::sign_record`); `put-seen FILE --team T
//! --domain D` feeds it to `seen::accept` as if sent by the record's own device and prints `{"outcome","reason"}`.
//!
//! Key file: `{"device","ed25519_pub","x25519" (public),"mlkem" (b64 public),"keyfile"}`. `DeviceIdentity` cannot hand out
//! its Ed25519 seed (no accessor), so the secret travels as `keyfile`: b64 of `to_encrypted` under the fixed public
//! passphrase [`KEY_PASSPHRASE`] with a light Argon2 profile; the 0600 mode is the protection, as for every key file.
//! `signer: {"file": ...}` loads it back with `from_encrypted`. The profile is the default one (`--profile` is consumed by
//! `main` before dispatch and does not reach here; `SSHUB_DATA_DIR` and friends apply).
//!
//! Spec nulls are filled from the db (chain tip of the signer, max lamport) or `tip`, then defaults; explicit values are
//! signed as given. The body is spliced verbatim into the op preamble and parsed by the proto's `decode_op`, which also
//! enforces that the whole op is canonical.

use anyhow::{anyhow, bail, ensure, Context, Result};
use rand_core::{OsRng, RngCore};
use serde::de::IgnoredAny;
use serde_json::{json, Value};
use sshub_sync_proto::crypto::Argon2Profile;
use sshub_sync_proto::team::DomainId;

use crate::store::LauncherStore;
use crate::sync::crypto::{DeviceIdentity, ALG_CURRENT};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::canonical::{b64_decode, b64_encode, decode_op};
use crate::sync::oplog::{IngestOutcome, Op};
use crate::sync::protocol::{SeenHeadRef, WireSeen};
use crate::team::domain;
use crate::team::seen;

/// Passphrase of the key file's `keyfile` member (not a secret: see the module doc).
pub const KEY_PASSPHRASE: &str = "sshub-team-forger";
const LIGHT: Argon2Profile = Argon2Profile {
    mem_kib: 8,
    iters: 1,
};

thread_local! {
    /// The profile the dispatcher resolved; every verb of this process reads it.
    static PROFILE: std::cell::RefCell<Option<crate::profile::ProfilePaths>> = const { std::cell::RefCell::new(None) };
}

/// `sshub team-forge <sub> ...`: the dispatcher passes the profile it already resolved.
pub fn main_forge(paths: &crate::profile::ProfilePaths, args: &[String]) -> Result<i32> {
    PROFILE.with(|p| *p.borrow_mut() = Some(paths.clone()));
    match dispatch(args) {
        Ok(()) => Ok(0),
        Err(e) => {
            eprintln!("team-forge: {e:#}");
            Ok(1)
        }
    }
}

/// The identity a spec's `signer` names: `{"team":hex16}` (this profile's team key) or `{"file":path}`.
fn signer_of(paths: &crate::profile::ProfilePaths, spec: &Value) -> Result<DeviceIdentity> {
    let signer = spec.get("signer").context("spec lacks \"signer\"")?;
    match (
        signer.get("team").and_then(Value::as_str),
        signer.get("file").and_then(Value::as_str),
    ) {
        (Some(t), _) => {
            let store = crate::credentials::open_ungated_for_profile(paths);
            domain::identity(paths, store.as_ref(), &id16(t)?)
        }
        (None, Some(f)) => load_key_file(f),
        _ => bail!("\"signer\" must be {{\"team\":..}} or {{\"file\":..}}"),
    }
}

/// `seen SPEC.json [--out FILE]`: the signed `WireSeen` of plan 3.4, values signed as given (`ts: null` = now).
fn seen_cmd(args: &[String]) -> Result<()> {
    let spec_path = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .context("usage: team-forge seen SPEC.json [--out FILE]")?;
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(spec_path).with_context(|| format!("read {spec_path}"))?,
    )
    .context("spec is not JSON")?;
    let id = signer_of(&profile()?, &spec)?;
    let dom = id16(
        spec["domain"]
            .as_str()
            .context("\"domain\" must be hex16")?,
    )?;
    let counter = spec["counter"]
        .as_u64()
        .context("\"counter\" must be a non-negative integer")?;
    let ts = match spec.get("ts") {
        None | Some(Value::Null) => crate::store::now_ts(),
        Some(v) => v.as_i64().context("\"ts\" must be an integer or null")?,
    };
    let heads: Vec<SeenHeadRef> =
        serde_json::from_value(spec.get("heads").cloned().unwrap_or(json!([])))
            .context("\"heads\" must be [{device,seq,prefix}]")?;
    let rec = seen::sign_record(&id, &dom, counter, ts, &heads);
    ensure!(
        rec.sig != [0u8; 64],
        "a head or the device is not 16 lowercase hex, or more than 256 heads: nothing signed"
    );
    let v = serde_json::to_value(&rec)?;
    println!("{v}");
    if let Some(p) = flag(args, "--out")? {
        write_private(p, &format!("{v}\n"))?;
    }
    Ok(())
}

/// `put-seen FILE --team T --domain D`: the Hub's `seen::accept` on the domain DB, from the record's own device.
fn put_seen(args: &[String]) -> Result<()> {
    let file = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .context("usage: team-forge put-seen FILE --team T --domain D")?;
    let (team, dom) = (id16(need(args, "--team")?)?, id16(need(args, "--domain")?)?);
    let rec: WireSeen = serde_json::from_str(
        &std::fs::read_to_string(file).with_context(|| format!("read {file}"))?,
    )
    .with_context(|| format!("{file} is not a WireSeen"))?;
    let store = open_domain(&profile()?, &team, &dom)?;
    let from = rec.device.clone();
    let res = seen::accept(&store, dom, &from, vec![rec])
        .into_iter()
        .next()
        .context("no result")?;
    let (outcome, reason) = match res {
        Ok(()) => ("accepted", None),
        Err(e) => ("rejected", Some(e)),
    };
    println!("{}", json!({"outcome": outcome, "reason": reason}));
    Ok(())
}

fn dispatch(args: &[String]) -> Result<()> {
    match args {
        [c, rest @ ..] if c == "key" => key(rest),
        [c, rest @ ..] if c == "sign" => sign(rest),
        [c, rest @ ..] if c == "ingest-op" => ingest_op(rest),
        [c, rest @ ..] if c == "seen" => seen_cmd(rest),
        [c, rest @ ..] if c == "put-seen" => put_seen(rest),
        _ => bail!("usage: team-forge key|sign|ingest-op|seen|put-seen ..."),
    }
}

/// Value of `--name V` in `args`, if present.
fn flag<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => Ok(Some(
            args.get(i + 1)
                .with_context(|| format!("{name} needs a value"))?
                .as_str(),
        )),
    }
}

fn need<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
    flag(args, name)?.with_context(|| format!("missing {name}"))
}

fn id16(s: &str) -> Result<DomainId> {
    DomainId::parse(s).map_err(|e| anyhow!("bad id {s:?}: {e}"))
}

fn profile() -> Result<crate::profile::ProfilePaths> {
    if let Some(p) = PROFILE.with(|p| p.borrow().clone()) {
        return Ok(p);
    }
    match crate::profile::resolve_startup(&crate::profile::StartupOptions::default(), false)? {
        crate::profile::Startup::Silent(p) => Ok(p),
        crate::profile::Startup::Picker { .. } => {
            unreachable!("non-interactive resolution never returns Picker")
        }
    }
}

fn write_private(path: &str, text: &str) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("write {path}"))
}

/// The key file object of an identity (see the module doc).
pub fn key_file_json(id: &DeviceIdentity) -> Value {
    let p = id.public();
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 24]);
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    json!({
        "device": p.device_id(),
        "ed25519_pub": hex::encode(p.ed25519_pub),
        "x25519": hex::encode(p.x25519_pub),
        "mlkem": b64_encode(&p.mlkem_pub),
        "keyfile": b64_encode(&id.to_encrypted_with(KEY_PASSPHRASE, LIGHT, &salt, &nonce)),
    })
}

fn load_key_file(path: &str) -> Result<DeviceIdentity> {
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(path).with_context(|| format!("read {path}"))?,
    )
    .with_context(|| format!("{path} is not a key file"))?;
    let blob = v["keyfile"]
        .as_str()
        .and_then(b64_decode)
        .with_context(|| format!("{path} lacks \"keyfile\""))?;
    DeviceIdentity::from_encrypted(&blob, KEY_PASSPHRASE)
}

fn key(args: &[String]) -> Result<()> {
    let team = id16(need(args, "--team")?)?;
    let out = need(args, "--out")?;
    let paths = profile()?;
    let store = crate::credentials::open_ungated_for_profile(&paths);
    let id = domain::identity(&paths, store.as_ref(), &team)?;
    let v = key_file_json(&id);
    write_private(out, &format!("{v}\n"))?;
    println!("{}", json!({"device": v["device"], "file": out}));
    Ok(())
}

/// The domain DB of this profile; unknown team or domain is an error (nothing is created).
fn open_domain(
    paths: &crate::profile::ProfilePaths,
    team: &DomainId,
    dom: &DomainId,
) -> Result<LauncherStore> {
    ensure!(
        domain::teams(paths)?.contains(team),
        "unknown team {}",
        team.hex()
    );
    let kind = if dom == team {
        DomainKind::Roster
    } else {
        ensure!(
            domain::list(paths, team)?.iter().any(|(d, _)| d == dom),
            "unknown domain {}",
            dom.hex()
        );
        DomainKind::Share
    };
    domain::open(paths, team, dom, kind)
}

fn opt_u64(spec: &Value, k: &str) -> Result<Option<u64>> {
    match spec.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_u64().with_context(|| {
            format!("\"{k}\" must be a non-negative integer or null")
        })?)),
    }
}

fn sign(args: &[String]) -> Result<()> {
    let spec_path = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .context("usage: team-forge sign SPEC.json [--out FILE] [--ingest]")?;
    let out = flag(args, "--out")?;
    let ingest = args.iter().any(|a| a == "--ingest");
    let text = std::fs::read_to_string(spec_path).with_context(|| format!("read {spec_path}"))?;
    let spec: Value = serde_json::from_str(&text).context("spec is not JSON")?;

    let paths = profile()?;
    let id = signer_of(&paths, &spec)?;
    let device = id.public().device_id();

    let db = match spec.get("db") {
        None | Some(Value::Null) => None,
        Some(d) => {
            let f = |k: &str| {
                id16(
                    d.get(k)
                        .and_then(Value::as_str)
                        .with_context(|| format!("db lacks \"{k}\""))?,
                )
            };
            Some(open_domain(&paths, &f("team")?, &f("domain")?)?)
        }
    };
    // (seq, hash, lamport) the nulls are filled from
    let (tip_seq, tip_hash, max_lamport) = match (&db, spec.get("tip").filter(|t| !t.is_null())) {
        (Some(s), _) => {
            let (seq, hash) = s
                .sync_chain_heads()?
                .into_iter()
                .find(|(d, _, _)| *d == device)
                .map_or((0, [0u8; 32]), |(_, q, h)| (q, h));
            let lam = s.with_conn(|c| {
                Ok(
                    c.query_row("SELECT COALESCE(MAX(lamport),0) FROM sync_ops", [], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })? as u64;
            (seq, hash, lam)
        }
        (None, Some(t)) => (
            t["seq"].as_u64().context("tip.seq")?,
            hex_n::<32>(t["hash"].as_str().context("tip.hash")?)?,
            t["lamport"].as_u64().context("tip.lamport")?,
        ),
        (None, None) => (0, [0u8; 32], 0),
    };
    let seq = opt_u64(&spec, "seq")?.unwrap_or(tip_seq + 1);
    let lamport = opt_u64(&spec, "lamport")?.unwrap_or(max_lamport + 1);
    let prev = match spec.get("prev") {
        None | Some(Value::Null) => tip_hash,
        Some(v) => hex_n::<32>(v.as_str().context("\"prev\" must be hex64 or null")?)?,
    };
    let ts = match spec.get("ts") {
        None | Some(Value::Null) => crate::store::now_ts(),
        Some(v) => v.as_i64().context("\"ts\" must be an integer or null")?,
    };
    let epoch = opt_u64(&spec, "epoch")?.unwrap_or(0);
    let dom = match spec.get("domain") {
        None | Some(Value::Null) => None,
        Some(v) => Some(id16(
            v.as_str().context("\"domain\" must be hex16 or null")?,
        )?),
    };

    let alg = ALG_CURRENT.to_bytes();
    let mut pre = format!(
        "{{\"device_id\":\"{device}\",\"seq\":{seq},\"lamport\":{lamport},\"prev_hash\":\"{}\",\"timestamp\":{ts},\"epoch\":{epoch}",
        hex::encode(prev),
    );
    if let Some(d) = dom {
        pre.push_str(&format!(",\"domain\":\"{}\"", d.hex()));
    }
    pre.push_str(&format!(",\"alg\":[{},{}],\"body\":", alg[0], alg[1]));
    pre.push_str(raw_member(&text, "body")?);
    pre.push('}');

    let mut op =
        decode_op(pre.as_bytes(), [0u8; 64]).context("spec does not make a canonical op")?;
    let canonical = op.canonical_bytes();
    op.signature = id.sign(&canonical);
    let v = json!({
        "canonical": b64_encode(&canonical), "signature": hex::encode(op.signature),
        "op_hash": hex::encode(op.hash()), "device": device, "seq": seq,
    });
    println!("{v}");
    if let Some(p) = out {
        write_private(p, &format!("{v}\n"))?;
    }
    if ingest {
        println!(
            "{}",
            ingest_into(
                db.as_ref().context("--ingest needs a \"db\" in the spec")?,
                op
            )?
        );
    }
    Ok(())
}

/// `sync_ingest` (which settles team domains itself) and the final row of the op.
fn ingest_into(store: &LauncherStore, op: Op) -> Result<Value> {
    let hash = op.hash();
    let (outcome, why) = match store.sync_ingest(op)? {
        IngestOutcome::Applied => ("applied", None),
        IngestOutcome::Pending => ("pending", None),
        IngestOutcome::Rejected(r) => ("rejected", Some(r)),
        IngestOutcome::ForkProof(..) => ("rejected", Some("fork proof".to_string())),
    };
    let row = store.with_conn(|c| {
        use rusqlite::OptionalExtension;
        Ok(c.query_row(
            "SELECT state, reason FROM sync_ops WHERE op_hash = ?1",
            [&hash[..]],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?)
    })?;
    let (state, reason) = match row {
        Some((s, r)) => (
            if s == "approved" {
                "applied".to_string()
            } else {
                s
            },
            r.or(why),
        ),
        None => ("rejected".to_string(), why),
    };
    Ok(json!({"outcome": outcome, "state": state, "reason": reason}))
}

fn ingest_op(args: &[String]) -> Result<()> {
    let file = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .context("usage: team-forge ingest-op FILE --team T --domain D")?;
    let (team, dom) = (id16(need(args, "--team")?)?, id16(need(args, "--domain")?)?);
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(file).with_context(|| format!("read {file}"))?,
    )
    .with_context(|| format!("{file} is not JSON"))?;
    let canonical = v["canonical"]
        .as_str()
        .and_then(b64_decode)
        .context("\"canonical\" must be b64")?;
    let sig: [u8; 64] = hex::decode(
        v["signature"]
            .as_str()
            .context("\"signature\" must be hex")?,
    )?
    .try_into()
    .map_err(|_| anyhow!("signature must be 64 bytes"))?;
    let op = decode_op(&canonical, sig).context("not a canonical op")?;
    let store = open_domain(&profile()?, &team, &dom)?;
    println!("{}", ingest_into(&store, op)?);
    Ok(())
}

fn hex_n<const N: usize>(s: &str) -> Result<[u8; N]> {
    ensure!(
        s.len() == 2 * N
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "expected {} lowercase hex characters, got {s:?}",
        2 * N
    );
    let mut out = [0u8; N];
    hex::decode_to_slice(s, &mut out)?;
    Ok(out)
}

/// The raw text of top-level member `key` of the JSON object `text`, untouched, so the canonical key order of a body
/// survives (a parsed `Value` would reorder it).
fn raw_member<'a>(text: &'a str, key: &str) -> Result<&'a str> {
    let b = text.as_bytes();
    let (mut depth, mut i) = (0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                let start = i + 1;
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                let after = text[i + 1..].trim_start();
                if depth == 1 && &text[start..i] == key && after.starts_with(':') {
                    let value = after[1..].trim_start();
                    let mut it =
                        serde_json::Deserializer::from_str(value).into_iter::<IgnoredAny>();
                    it.next().context("empty value")??;
                    return Ok(&value[..it.byte_offset()]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    bail!("spec lacks \"{key}\"")
}
