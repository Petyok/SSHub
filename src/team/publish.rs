//! Team verbs that put host entries into a space: publish, unpublish, space copy, the host key pin,
//! the add-device invite and the Hub re-key. Every append goes through
//! `sync_append_local_batch_with` (one transaction, ONE settle for N ops), because a host uid derives
//! from the seq of the op that creates it (plan 3.2) and only the batch call knows that seq.

use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use sshub_sync_proto::team::{CredsMode, DomainId, HubRef, Role, ShareId, TeamId, TeamOp};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::{DeleteHostOutcome, LauncherStore, ManagedHost};
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{DeviceId, HostFields, Op, OpBody, Uid};
use crate::team::bootstrap::ClaimString;
use crate::team::invite::{self, InviteLink};
use crate::team::{domain, roster};
use crate::SshHost;

use sshub_sync_proto::team::Approver;

#[derive(Clone, Copy, Debug, Default)]
pub struct PublishOpts {
    /// Delete the personal copy after the share holds the host. Default keeps it.
    pub remove_mine: bool,
    /// `--new`: publish under a new uid even when this host was published before.
    pub new: bool,
}

#[derive(Clone, Debug)]
pub struct PublishedHost {
    pub host: String,
    pub uid: Uid,
    pub pin: Option<[u8; 32]>,
    /// A re-publish found nothing changed and appended nothing (the verb prints `Nothing to update`).
    pub unchanged: bool,
}

#[cfg(test)]
thread_local! {
    /// Calls of the one batch append in this thread; the settle-count test reads it.
    pub(crate) static BATCH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const UID_LABEL: &[u8] = b"sshub/team/uid/v1";

fn h8(parts: &[&[u8]]) -> [u8; 8] {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 8];
    out.copy_from_slice(&h.finalize().as_bytes()[..8]);
    out
}

/// `host_uid = uid_tag(creator) || H(label || creator_id || creating_seq_u64_be)` (plan 3.2).
pub(crate) fn derive_host_uid(creator: &DeviceId, seq: u64) -> Result<Uid> {
    let id = hex::decode(creator).context("device id is not hex")?;
    let mut uid = [0u8; 16];
    uid[..8].copy_from_slice(&h8(&[UID_LABEL, &id]));
    uid[8..].copy_from_slice(&h8(&[UID_LABEL, &id, &seq.to_be_bytes()]));
    Ok(uid)
}

/// What a share carries of a host: connection fields only. Favorite, saved-password flags, identity and
/// group membership are personal and stay out (Stage 1 shares host entries, no credentials).
/// A hop that names a saved host (`#<uid>`) points into another space's uids and would resolve to
/// nothing for the readers, so it is not carried.
pub(crate) fn fields_of(h: &ManagedHost) -> HostFields {
    let hop = h.proxy_jump.clone().filter(|j| !j.contains('#'));
    HostFields {
        name: Some(h.name.clone()),
        label: Some(h.label.clone()),
        address: Some(h.address.clone()),
        port: Some(h.port),
        username: Some(h.username.clone()),
        proxy_jump: Some(hop),
        forward_agent: Some(h.forward_agent),
        remote_command: Some(h.remote_command.clone()),
        transport: Some(h.transport.map(|t| t.to_db().to_string())),
        environment: Some(h.environment.clone()),
        os_icon: Some(h.os_icon.clone()),
        tags: Some(h.tags.clone()),
        notes: Some(h.notes.clone()),
        ..HostFields::default()
    }
}

/// Append one `HostUpsert` per entry of `items` (plus the `HostPin` of entries that carry one, right
/// after their upsert) in ONE batch. Returns the new uids in input order and all appended ops.
pub(crate) fn append_hosts(
    share: &LauncherStore,
    id: &DeviceIdentity,
    items: &[(HostFields, Option<[u8; 32]>)],
) -> Result<(Vec<Uid>, Vec<Op>)> {
    let me = id.public().device_id();
    // Op index -> (item, is_pin). Seqs come in order, so item k's upsert seq is seqs[offset_k].
    let mut plan: Vec<(usize, usize, bool)> = Vec::new(); // (item, upsert op index, is_pin)
    for (k, (_, pin)) in items.iter().enumerate() {
        let at = plan.len();
        plan.push((k, at, false));
        if pin.is_some() {
            plan.push((k, at, true));
        }
    }
    #[cfg(test)]
    BATCH_CALLS.with(|c| c.set(c.get() + 1));
    let ops = share.sync_append_local_batch_with(id, plan.len(), |seqs, i| {
        let (k, at, is_pin) = plan[i];
        let uid = derive_host_uid(&me, seqs[at])?;
        let (fields, pin) = &items[k];
        Ok(if is_pin {
            let fp = pin.ok_or_else(|| anyhow!("pin op without a pin"))?;
            OpBody::Team(TeamOp::HostPin { host_uid: uid, fp })
        } else {
            OpBody::HostUpsert {
                host_uid: uid,
                fields: fields.clone(),
            }
        })
    })?;
    let uids = plan
        .iter()
        .zip(&ops)
        .filter(|((_, _, is_pin), _)| !is_pin)
        .map(|(_, op)| match &op.body {
            OpBody::HostUpsert { host_uid, .. } => Ok(*host_uid),
            _ => Err(anyhow!("batch returned an unexpected body")),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((uids, ops))
}

fn open_share_for(paths: &ProfilePaths, team: &TeamId, share: &ShareId) -> Result<LauncherStore> {
    let roster = domain::open(paths, team, team, DomainKind::Roster)?;
    domain::open_share(paths, team, share, &roster)
}

/// Publish one host into a space. The personal copy stays unless `opts.remove_mine`. The host key pin is
/// best effort: when `ssh-keyscan` cannot reach the host the host is still published, `pin` is `None`
/// and the CLI says so.
pub fn publish(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    share: &ShareId,
    host: &ManagedHost,
    opts: PublishOpts,
) -> Result<PublishedHost> {
    publish_with(paths, store, team, share, host, opts, &capture_pin)
}

/// `<team_dir>/published.json`: space hex16 -> personal host name -> shared host_uid hex32. Local only.
type Published = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

fn published_path(paths: &ProfilePaths, team: &TeamId) -> std::path::PathBuf {
    domain::team_dir(paths, team).join("published.json")
}

fn read_published(path: &std::path::Path) -> Result<Published> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Published::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn write_published(path: &std::path::Path, map: &Published) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(map)?)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Hosts the share projects, with their uids.
fn shared_hosts(st: &LauncherStore) -> Result<Vec<(Uid, ManagedHost)>> {
    let hosts = st.list_hosts()?;
    st.with_conn(|conn| {
        let mut out = Vec::new();
        for h in hosts {
            if let Some(uid) = crate::store::host_uid_on(conn, h.id)? {
                out.push((uid, h));
            }
        }
        Ok(out)
    })
}

/// The fields of `want` that differ from `have`; everything else stays untouched (`None`).
fn changed_fields(have: &HostFields, want: &HostFields) -> HostFields {
    macro_rules! diff {
        ($($f:ident),*) => { HostFields { $($f: if have.$f == want.$f { None } else { want.$f.clone() },)* ..HostFields::default() } };
    }
    diff!(
        name,
        label,
        address,
        port,
        username,
        proxy_jump,
        forward_agent,
        remote_command,
        transport,
        environment,
        os_icon,
        tags,
        notes
    )
}

fn is_empty_patch(f: &HostFields) -> bool {
    *f == HostFields::default()
}

/// Who put the host `uid` into the space: the member name of the author of its first upsert.
fn added_by(paths: &ProfilePaths, team: &TeamId, st: &LauncherStore, uid: &Uid) -> Result<String> {
    for d in st.sync_devices()? {
        let hit = st
            .sync_chain_tail(&d.id, 0)?
            .iter()
            .any(|o| matches!(&o.body, OpBody::HostUpsert { host_uid, .. } if host_uid == uid));
        if hit {
            let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
            return Ok(roster::members(&roster_store)?
                .into_iter()
                .find(|m| m.device == d.id)
                .map_or(d.id.clone(), |m| m.member_name));
        }
    }
    Ok("another member".to_string())
}

pub(crate) fn publish_with(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    share: &ShareId,
    host: &ManagedHost,
    opts: PublishOpts,
    scan: &dyn Fn(&SshHost) -> Result<[u8; 32]>,
) -> Result<PublishedHost> {
    let id = domain::identity(paths, store, team)?;
    let share_store = open_share_for(paths, team, share)?;
    let map_file = published_path(paths, team);
    let mut map = read_published(&map_file)?;
    let space = share.hex();
    let mapped = map
        .get(&space)
        .and_then(|m| m.get(&host.name))
        .and_then(|h| crate::store::uid_from_hex(h));
    let existing = shared_hosts(&share_store)?;
    let want = fields_of(host);

    // Upsert: this host was published before and is still in the space.
    let mine = mapped
        .filter(|_| !opts.new)
        .and_then(|u| existing.iter().find(|(x, _)| *x == u));
    let (uid, pin, unchanged) = if let Some((uid, current)) = mine {
        let u = *uid;
        let patch = changed_fields(&fields_of(current), &want);
        // The host key is looked at again on every publish: a changed key must reach the space as a
        // `HostPin` (the members' changed-pin hold fires on it), not stay unseen because the host was
        // published before.
        let mut ssh = SshHost::new(host.name.clone());
        ssh.hostname = Some(host.address.clone());
        ssh.port = host.port;
        let scanned = scan(&ssh).ok();
        let last = last_pin_of(&share_store, &id.public().device_id(), &u)?;
        let new_pin = scanned.filter(|fp| Some(*fp) != last);
        let fields_changed = !is_empty_patch(&patch);
        if !fields_changed && new_pin.is_none() {
            (u, scanned, true)
        } else {
            #[cfg(test)]
            BATCH_CALLS.with(|c| c.set(c.get() + 1));
            let ops: Vec<OpBody> = fields_changed
                .then(|| OpBody::HostUpsert {
                    host_uid: u,
                    fields: patch.clone(),
                })
                .into_iter()
                .chain(new_pin.map(|fp| OpBody::Team(TeamOp::HostPin { host_uid: u, fp })))
                .collect();
            share_store.sync_append_local_batch_with(&id, ops.len(), |_, i| Ok(ops[i].clone()))?;
            (u, scanned, false)
        }
    } else {
        // A host of that name that this device did not publish belongs to someone else.
        let own: Vec<Uid> = map
            .get(&space)
            .map(|m| {
                m.values()
                    .filter_map(|h| crate::store::uid_from_hex(h))
                    .collect()
            })
            .unwrap_or_default();
        if let Some((uid, _)) = existing
            .iter()
            .find(|(u, h)| h.name == host.name && !own.contains(u))
        {
            let who = added_by(paths, team, &share_store, uid)?;
            let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
            let space_name = roster::spaces(&roster_store)?
                .into_iter()
                .find(|r| r.share == *share)
                .map_or(space.clone(), |r| r.name);
            bail!(
                "Can't publish {0}: the space {space_name} already has a host with that name, added by {who}. Rename yours or ask {who} to change it.",
                host.name
            );
        }
        let mut ssh = SshHost::new(host.name.clone());
        ssh.hostname = Some(host.address.clone());
        ssh.port = host.port;
        let pin = scan(&ssh).ok();
        let (uids, _) = append_hosts(&share_store, &id, &[(want, pin)])?;
        map.entry(space)
            .or_default()
            .insert(host.name.clone(), crate::store::uid_hex(&uids[0]));
        write_published(&map_file, &map)?;
        (uids[0], pin, false)
    };
    if opts.remove_mine {
        let personal = LauncherStore::open(paths.launcher_db())?;
        match personal.delete_host(host.id)? {
            DeleteHostOutcome::Deleted => {}
            other => bail!("published, but the personal copy was not removed: {other:?}"),
        }
    }
    Ok(PublishedHost {
        host: host.name.clone(),
        uid,
        pin,
        unchanged,
    })
}

/// The key this device last pinned for `uid` in the space (its own newest `HostPin`, whether or not it has
/// been applied or is still held by the members): what a re-publish compares a fresh scan with.
fn last_pin_of(share: &LauncherStore, me: &DeviceId, uid: &Uid) -> Result<Option<[u8; 32]>> {
    let rows: Vec<(Vec<u8>, Vec<u8>)> = share.with_conn(|c| {
        let mut st = c.prepare(
            "SELECT canonical, signature FROM sync_ops WHERE kind = 'HostPin' AND device_id = ?1 ORDER BY seq",
        )?;
        let rows = st
            .query_map([me], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    let mut last = None;
    for (canonical, sig) in rows {
        let Ok(sig) = <[u8; 64]>::try_from(sig) else {
            continue;
        };
        let Ok(op) = Op::from_canonical(&canonical, sig) else {
            continue;
        };
        if let OpBody::Team(TeamOp::HostPin { host_uid, fp }) = op.body {
            if host_uid == *uid {
                last = Some(fp);
            }
        }
    }
    Ok(last)
}

/// Take a host out of a space (a `HostDelete` of its uid).
pub fn unpublish(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    share: &ShareId,
    host_uid: &Uid,
) -> Result<()> {
    let id = domain::identity(paths, store, team)?;
    let share_store = open_share_for(paths, team, share)?;
    let uid = *host_uid;
    #[cfg(test)]
    BATCH_CALLS.with(|c| c.set(c.get() + 1));
    share_store
        .sync_append_local_batch_with(&id, 1, |_, _| Ok(OpBody::HostDelete { host_uid: uid }))?;
    Ok(())
}

/// Unpublish by the personal host name recorded in `published.json` (`name` or `<space>/<name>`; the
/// space part must name `share` by hex16 or be its roster name). `None`: unmapped, nothing appended.
pub fn unpublish_by_name(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    share: &ShareId,
    name: &str,
) -> Result<Option<Uid>> {
    let bare = match name.split_once('/') {
        Some((space, rest)) => {
            let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
            let space_name = roster::spaces(&roster_store)?
                .into_iter()
                .find(|r| r.share == *share)
                .map(|r| r.name);
            if space != share.hex() && Some(space) != space_name.as_deref() {
                return Ok(None);
            }
            rest
        }
        None => name,
    };
    let map_file = published_path(paths, team);
    let mut map = read_published(&map_file)?;
    let space = share.hex();
    let Some(uid) = map
        .get(&space)
        .and_then(|m| m.get(bare))
        .and_then(|h| crate::store::uid_from_hex(h))
    else {
        return Ok(None);
    };
    unpublish(paths, store, team, share, &uid)?;
    if let Some(m) = map.get_mut(&space) {
        m.remove(bare);
        if m.is_empty() {
            map.remove(&space);
        }
    }
    write_published(&map_file, &map)?;
    Ok(Some(uid))
}

/// Copy the HOSTS of one space into a new space. Groups, identities and credentials do not travel; the
/// copies get new uids derived from the copier's own ops, all in one batch.
pub fn space_copy(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    from: &ShareId,
    name: &str,
) -> Result<ShareId> {
    let source = open_share_for(paths, team, from)?;
    let items: Vec<(HostFields, Option<[u8; 32]>)> = source
        .list_hosts()?
        .iter()
        .map(|h| (fields_of(h), None))
        .collect();
    let new = roster::space_create(paths, store, team, name, CredsMode::None)?;
    if items.is_empty() {
        return Ok(new);
    }
    let id = domain::identity(paths, store, team)?;
    let target = open_share_for(paths, team, &new)?;
    append_hosts(&target, &id, &items)?;
    Ok(new)
}

/// `ssh-keyscan -t ed25519` the host and return the 32-byte key.
pub fn capture_pin(host: &SshHost) -> Result<[u8; 32]> {
    capture_pin_with("ssh-keyscan", host)
}

pub(crate) fn capture_pin_with(program: &str, host: &SshHost) -> Result<[u8; 32]> {
    let target = host.hostname.as_deref().unwrap_or(&host.name);
    if target.is_empty() || target.starts_with('-') {
        bail!("not a host name: {target:?}");
    }
    let mut cmd = Command::new(program);
    cmd.args(["-t", "ed25519", "-T", "10"]);
    if let Some(p) = host.port {
        cmd.arg("-p").arg(p.to_string());
    }
    let out = cmd
        .arg(target)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("run {program}"))?;
    if !out.status.success() {
        bail!("{program} failed for {target}");
    }
    parse_keyscan(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| anyhow!("{target} offered no ed25519 host key"))
}

/// `<host> ssh-ed25519 <b64>`: the blob is `u32 len, "ssh-ed25519", u32 len, key[32]`.
fn parse_keyscan(out: &str) -> Option<[u8; 32]> {
    for line in out.lines().filter(|l| !l.starts_with('#')) {
        let mut f = line.split_whitespace();
        let (Some(_), Some("ssh-ed25519"), Some(b64)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(blob) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            continue;
        };
        let name = b"ssh-ed25519";
        let mut want = Vec::with_capacity(51);
        want.extend_from_slice(&(name.len() as u32).to_be_bytes());
        want.extend_from_slice(name);
        want.extend_from_slice(&32u32.to_be_bytes());
        if blob.len() == want.len() + 32 && blob.starts_with(&want) {
            let mut key = [0u8; 32];
            key.copy_from_slice(&blob[want.len()..]);
            return Some(key);
        }
    }
    None
}

/// An invite that adds another device to MY member: approver is my own device, `for_member` is me.
pub fn add_device_invite(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<InviteLink> {
    let (link, _) = add_device_invite_local(paths, store, team)?;
    invite::publish_roster(paths, team)?;
    Ok(link)
}

/// The invite of [`add_device_invite`] without the trip to the Hub (tests share it).
pub(crate) fn add_device_invite_local(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
) -> Result<(InviteLink, crate::sync::oplog::Op)> {
    let id = domain::identity(paths, store, team)?;
    let me: DeviceId = id.public().device_id();
    let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
    let row = roster::members(&roster_store)?
        .into_iter()
        .find(|m| m.device == me)
        .ok_or_else(|| anyhow!("this device is not a member of the team"))?;
    invite::invite_create_local(
        paths,
        store,
        team,
        "new device",
        // The member's own role comes with the device (`MemberDeviceAdd`); the invite role is never
        // read for an add-device, and an owner cannot be an invite role.
        Role::Reader,
        &[],
        Approver::Device(me.clone()),
        Some(row.member),
        crate::store::now_ts(),
    )
}

/// Move the team to the Hub of `claim` (design 4.6): one `HubKey` per domain (generation +1 over the
/// domain's tip), delivered to the OLD Hub first so members still there follow it; then the new Hub's
/// host key is pinned and the roster goes through its restore claim door; then a real round with the new
/// Hub confirms each domain. A domain is reported `true` only when the new Hub confirmed it. Resumable:
/// a tip that already names this Hub is not appended again, and a claim door that is already closed on
/// this very team counts as taken.
pub fn rekey_all(
    paths: &ProfilePaths,
    store: &dyn PasswordStore,
    team: &TeamId,
    claim: &ClaimString,
) -> Result<Vec<(DomainId, bool)>> {
    let id = domain::identity(paths, store, team)?;
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::team::agent::with_key(&id, |agent| {
        rekey_all_over(
            paths,
            team,
            &id,
            claim,
            crate::store::now_ts(),
            &crate::team::client::SshHub {
                agent,
                cancel: &cancel,
            },
        )
    })
}

pub(crate) fn rekey_all_over(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    claim: &ClaimString,
    now: i64,
    hub: &dyn crate::team::client::Hubward,
) -> Result<Vec<(DomainId, bool)>> {
    let appended = rekey_local(paths, team, id, claim)?;
    // 1. the old Hub learns the HubKeys (best effort: it may be the very Hub that is gone)
    match crate::team::client::round_pinned(paths, team, id, now, hub) {
        Ok(r) if r.roster.is_ok() => {}
        Ok(r) => eprintln!(
            "hub-rekey: the old Hub was not told: {}",
            r.roster.err().unwrap_or_default()
        ),
        Err(e) => eprintln!("hub-rekey: the old Hub was not told: {e:#}"),
    }
    // 2. the new Hub's key, then the roster through its restore door
    let known_hosts = domain::team_dir(paths, team).join("known_hosts");
    hub.pin(&claim.hub, &claim.hub_fp, &known_hosts)
        .with_context(|| format!("pin the new Hub at {}", claim.hub))?;
    let roster_store = domain::open(paths, team, team, DomainKind::Roster)?;
    let pushed = hub.claim_push(paths, team, claim, &mut || {
        Ok(crate::team::bootstrap::roster_ops(&roster_store)?
            .iter()
            .map(|o| (o.canonical_bytes(), o.signature))
            .collect())
    });
    if let Err(e) = pushed {
        // A door that was already used for this team (an earlier run got through) is fine; anything else
        // is the report: nothing was confirmed.
        let text = format!("{e:#}");
        if !(text.contains("already has a team") || text.contains("already set up")) {
            eprintln!("hub-rekey: the new Hub did not take the roster: {text}");
            return Ok(appended.into_iter().map(|(d, _)| (d, false)).collect());
        }
    }
    // 3. a real round with the new Hub: what it answers is what it holds
    let report = crate::team::client::round_over(paths, team, id, now, hub)?;
    if let Err(why) = &report.roster {
        eprintln!("hub-rekey: the new Hub did not confirm the roster: {why}");
    }
    for (space, res) in &report.per_space {
        if let Err(why) = res {
            eprintln!(
                "hub-rekey: the new Hub did not confirm space {}: {why}",
                space.hex()
            );
        }
    }
    Ok(appended
        .into_iter()
        .map(|(dom, ok)| {
            let confirmed = if dom == *team {
                report.roster.is_ok()
            } else {
                report.per_space.iter().any(|(s, r)| *s == dom && r.is_ok())
            };
            (dom, ok && confirmed)
        })
        .collect())
}

/// The local half: appends the `HubKey` of every domain this device holds. A domain whose tip already
/// names this Hub is skipped and reported `true`; one that fails is reported `false`, the others still run.
pub(crate) fn rekey_local(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    claim: &ClaimString,
) -> Result<Vec<(DomainId, bool)>> {
    let mut report = Vec::new();
    for (dom, kind) in domain::list(paths, team)? {
        let ok = rekey_one(paths, team, id, claim, &dom, kind).unwrap_or_else(|e| {
            eprintln!("hub-rekey {}: {e:#}", dom.hex());
            false
        });
        report.push((dom, ok));
    }
    Ok(report)
}

fn rekey_one(
    paths: &ProfilePaths,
    team: &TeamId,
    id: &DeviceIdentity,
    claim: &ClaimString,
    dom: &DomainId,
    kind: DomainKind,
) -> Result<bool> {
    let st = domain::open(paths, team, dom, kind)?;
    // A share log may carry no HubKey yet (only its genesis relay): then this is generation 1 there.
    let tip = match kind {
        DomainKind::Roster => Some(roster::hub(&st)?),
        _ => roster::hub(&st).ok(),
    };
    if tip
        .as_ref()
        .is_some_and(|t| t.address == claim.hub && t.ssh_fp == claim.hub_fp)
    {
        return Ok(true);
    }
    let relay = claim.hub_pub.clone();
    let me = id.public().device_id();
    let basis = roster::basis_of(&st, &me)?;
    let hub = HubRef {
        address: claim.hub.clone(),
        ssh_fp: claim.hub_fp,
        generation: tip.as_ref().map_or(1, |t| t.generation + 1),
        prev: tip.map(|t| t.op),
    };
    #[cfg(test)]
    BATCH_CALLS.with(|c| c.set(c.get() + 1));
    st.sync_append_local_batch_with(id, 1, |_, _| {
        Ok(OpBody::Team(TeamOp::HubKey {
            hub: hub.clone(),
            relay: relay.clone(),
            basis: basis.clone(),
        }))
    })?;
    Ok(true)
}
