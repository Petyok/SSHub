//! The projection hash of a team database (plan 3.9, A1): BLAKE3 over the DERIVED tables in canonical row
//! order plus the sorted `(op_hash, state, reason)` list of every authority op and of every content op that
//! no human decided. Local tables and fork evidence are excluded, so two devices that hold the same ops agree.

use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::Connection;

use super::migrate_team::DERIVED_TABLES;

fn put(h: &mut blake3::Hasher, v: ValueRef<'_>) {
    match v {
        ValueRef::Null => {
            h.update(&[0]);
        }
        ValueRef::Integer(i) => {
            h.update(&[1]);
            h.update(&i.to_be_bytes());
        }
        ValueRef::Real(f) => {
            h.update(&[2]);
            h.update(&f.to_be_bytes());
        }
        ValueRef::Text(t) => {
            h.update(&[3]);
            h.update(&(t.len() as u64).to_be_bytes());
            h.update(t);
        }
        ValueRef::Blob(b) => {
            h.update(&[4]);
            h.update(&(b.len() as u64).to_be_bytes());
            h.update(b);
        }
    }
}

/// `received_at` columns are local arrival times and stay out of the hash.
const LOCAL_COLUMNS: &[&str] = &["received_at"];

pub fn team_projection_hash(conn: &Connection) -> Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    h.update(b"sshub/team/projection/v1");
    for table in DERIVED_TABLES {
        h.update(table.as_bytes());
        // `SELECT *` ordered by every column: the order is canonical whatever the insertion order was
        let cols: Vec<String> = {
            let mut s = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let rows = s.query_map([], |r| r.get::<_, String>(1))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let keep: Vec<&String> = cols
            .iter()
            .filter(|c| !LOCAL_COLUMNS.contains(&c.as_str()))
            .collect();
        let list = keep
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut s = conn.prepare(&format!("SELECT {list} FROM {table} ORDER BY {list}"))?;
        let n = keep.len();
        let mut rows = s.query([])?;
        while let Some(row) = rows.next()? {
            for i in 0..n {
                put(&mut h, row.get_ref(i)?);
            }
        }
    }
    h.update(b"ops");
    let mut s = conn.prepare(
        "SELECT op_hash, state, COALESCE(reason, '') FROM sync_ops
         WHERE kind NOT IN ('HostUpsert','HostDelete','GroupUpsert','GroupDelete','IdentityUpsert','IdentityDelete','HostPin')
            OR state NOT IN ('approved','rejected')
         ORDER BY op_hash",
    )?;
    let mut rows = s.query([])?;
    while let Some(row) = rows.next()? {
        put(&mut h, row.get_ref(0)?);
        put(&mut h, row.get_ref(1)?);
        put(&mut h, row.get_ref(2)?);
    }
    Ok(*h.finalize().as_bytes())
}
