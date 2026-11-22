//! The tables of a team database (plan 3.9), created only by `domain::open` in team DBs; a personal database
//! never gets them. Derived tables are rebuilt by `authority::settle`; local tables are never touched by it.

use anyhow::Result;
use rusqlite::Connection;

const TEAM_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS team_members (
  device_id TEXT NOT NULL, member_id BLOB NOT NULL, name TEXT NOT NULL,
  role TEXT NOT NULL CHECK (role IN ('owner','admin','writer','reader','relay')),
  from_seq INTEGER NOT NULL, basis_op BLOB, basis_dev TEXT, chain_len INTEGER NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('active','cut','held')),
  is_recovery INTEGER NOT NULL DEFAULT 0, via_recovery INTEGER NOT NULL DEFAULT 0,
  cut_op BLOB, cut_last_seq INTEGER, cut_at INTEGER, added_op BLOB NOT NULL, grant_op BLOB NOT NULL,
  PRIMARY KEY (device_id, from_seq));
CREATE TABLE IF NOT EXISTS team_grants (op_hash BLOB NOT NULL, device_id TEXT NOT NULL, role TEXT NOT NULL, chain_len INTEGER NOT NULL, valid INTEGER NOT NULL, PRIMARY KEY (op_hash, device_id));
CREATE TABLE IF NOT EXISTS team_policy (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_spaces (share_id BLOB PRIMARY KEY, name TEXT NOT NULL, creds TEXT NOT NULL, op_hash BLOB NOT NULL, state TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_invites (invite_id BLOB PRIMARY KEY, approver TEXT NOT NULL, role TEXT NOT NULL, spaces TEXT NOT NULL, for_member BLOB, expiry INTEGER NOT NULL, ssh_pub BLOB NOT NULL, label TEXT NOT NULL, creator TEXT NOT NULL, op_hash BLOB NOT NULL, state TEXT NOT NULL CHECK (state IN ('open','used','revoked')), used_by BLOB);
CREATE TABLE IF NOT EXISTS team_hub (generation INTEGER PRIMARY KEY, address TEXT NOT NULL, ssh_fp BLOB NOT NULL, relay_device TEXT NOT NULL, op_hash BLOB NOT NULL, valid INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_held (op_hash BLOB PRIMARY KEY, device_id TEXT NOT NULL, seq INTEGER NOT NULL, missing BLOB NOT NULL, bytes INTEGER NOT NULL, received_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_owner (op_hash BLOB PRIMARY KEY, kind TEXT NOT NULL, new_owner BLOB, owner_seen TEXT, state TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_recovery (member_id BLOB PRIMARY KEY, recovery_device TEXT NOT NULL, registrar TEXT NOT NULL, op_hash BLOB NOT NULL, last_used INTEGER, state TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_seen (device_id TEXT PRIMARY KEY, counter INTEGER NOT NULL, ts INTEGER NOT NULL, heads BLOB NOT NULL, sig BLOB NOT NULL, received_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_device_format (device_id TEXT PRIMARY KEY, team_format INTEGER NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_exposure_ack (op_hash BLOB PRIMARY KEY, removal BLOB NOT NULL, reason TEXT NOT NULL, by_device TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_forks (device_id TEXT NOT NULL, seq INTEGER NOT NULL, op_a BLOB NOT NULL, op_b BLOB NOT NULL, PRIMARY KEY (device_id, seq));
CREATE TABLE IF NOT EXISTS team_pins (host_uid BLOB PRIMARY KEY, fp BLOB NOT NULL, op_hash BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS team_approved_hops (host_uid BLOB PRIMARY KEY, approved_at INTEGER NOT NULL, via TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS team_first_seen (host_uid BLOB PRIMARY KEY, first_seen INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_hub_heads (device_id TEXT PRIMARY KEY, seq INTEGER NOT NULL, op_hash BLOB NOT NULL);
";

/// Names of the tables `authority::settle` rebuilds, in the order the projection hash reads them.
pub const DERIVED_TABLES: &[&str] = &[
    "team_members",
    "team_grants",
    "team_policy",
    "team_spaces",
    "team_invites",
    "team_hub",
    "team_held",
    "team_owner",
    "team_recovery",
    "team_exposure_ack",
    "team_pins",
];

/// Create the team tables (idempotent).
pub fn migrate_team(conn: &Connection) -> Result<()> {
    conn.execute_batch(TEAM_SCHEMA)?;
    Ok(())
}
