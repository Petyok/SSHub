//! Hub-side cap of plan 3.9b: op bytes per domain DB. The per-member, per-device and per-domain op
//! counts are enforced at ingest by the domain layer; this is the one limit only the Hub can see.
//! Rejects are logged to stderr (stdout carries frames).

use std::io::Write;
use std::path::Path;

use sshub_sync_proto::team::DomainId;

/// A domain database (with its WAL) above this refuses more rounds: `domain full`.
pub(crate) const DOMAIN_DB_BYTES_CAP: u64 = 256 * 1024 * 1024;

/// The line a reject is logged as.
pub(crate) fn reject_line(domain: &DomainId, device: &str, why: &str) -> String {
    let clean = |s: &str| {
        s.chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>()
    };
    format!(
        "sshub team-hub: rejected domain={} device={} why={}",
        domain.hex(),
        clean(device),
        clean(why)
    )
}

pub(crate) fn write_reject(out: &mut dyn Write, domain: &DomainId, device: &str, why: &str) {
    let _ = writeln!(out, "{}", reject_line(domain, device, why));
}

pub(crate) fn log_reject(domain: &DomainId, device: &str, why: &str) {
    write_reject(&mut std::io::stderr(), domain, device, why);
}

/// The domain a database file belongs to: `share-<hex16>.db`, or `roster.db` of `teams/<hex16>`.
fn domain_of(path: &Path) -> Option<DomainId> {
    let stem = path.file_stem()?.to_str()?;
    let id = match stem.strip_prefix("share-") {
        Some(id) => id.to_string(),
        None if stem == "roster" => path.parent()?.file_name()?.to_str()?.to_string(),
        None => return None,
    };
    DomainId::parse(&id).ok()
}

/// `Err("domain full")` when the file and its WAL together exceed the cap (and the reject is
/// logged). A missing file is empty.
pub(crate) fn check_domain_db(path: &Path) -> Result<(), String> {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    if size(path) + size(Path::new(&wal)) > DOMAIN_DB_BYTES_CAP {
        if let Some(d) = domain_of(path) {
            log_reject(&d, "-", "domain full");
        }
        return Err("domain full".into());
    }
    Ok(())
}
